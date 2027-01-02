//! Native end-to-end contracts for the `dot` CLI.
//!
//! Every scenario invokes the shipped Rust binary once and checks a
//! hand-written process contract plus independently observable state. Bash is
//! exercised only at the supported public user-hook boundary.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "linux", target_os = "android"))]
use std::os::fd::{AsRawFd as _, FromRawFd as _};
#[cfg(any(target_os = "linux", target_os = "android"))]
use std::os::unix::fs::OpenOptionsExt as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use dot_test_support::{TempDir, launcher_paths, real_tool, select_real_tool};

static PROCESS_ENV: Mutex<()> = Mutex::new(());

const EXPECTED_HELP: &str = concat!(
    "usage: dot <command> [<args>]\n",
    "\n",
    "Commands:\n",
    "  update           Converge the base repository, overlays, hooks, and provider\n",
    "  pull             Alias for update\n",
    "  fetch            Fetch the base repository and active Git overlays\n",
    "  push             Push the base repository and active Git overlays\n",
    "  status           Show base and overlay status\n",
    "  diff             Show base and overlay differences\n",
    "  cron             Show the installed user crontab\n",
    "  doctor           Run core and configured extension health checks\n",
    "  test             Run configured tests; provider suite is opt-in\n",
    "  init             Initialize or resume a client dotfiles repository\n",
    "  help             Show this command summary\n",
    "\n",
    "Run `dot init --help` for initialization and recovery syntax.\n",
);

const EXPECTED_INIT_USAGE: &[u8] = b"usage: dot init [--branch BRANCH] [--yes] REPOSITORY_URL\n       dot init --status\n       dot init --rollback\n";

fn process_env_guard() -> MutexGuard<'static, ()> {
    PROCESS_ENV
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// Put standard system tools ahead of developer-local wrappers while retaining
/// the ambient tail for platform-specific utilities used by individual tests.
fn fixture_path() -> OsString {
    let mut path = dot_test_support::system_path();
    let ambient = std::env::var_os("PATH").unwrap_or_default();
    if !ambient.is_empty() {
        path.push(":");
        path.push(ambient);
    }
    path
}

/// Whether an inherited variable steers Dot, Shdeps, or a non-interactive
/// Bash child, so a test must not pass it through from the developer's shell
/// (`DOT_REEXEC_EXPECTED_REVISION` alone fails even `dot version`).
fn steers_dot(key: &OsStr) -> bool {
    let key = key.to_string_lossy();
    key.starts_with("DOT_") || key.starts_with("SHDEPS_") || key == "BASH_ENV" || key == "ENV"
}

/// Drop the caller's Dot/Shdeps controls from `command`; each test sets
/// the ones it means explicitly.
fn scrub_dot_env(command: &mut Command) {
    for (key, _) in std::env::vars_os().filter(|(key, _)| steers_dot(key)) {
        command.env_remove(key);
    }
}

/// The binary under test, free of inherited Dot/Shdeps controls.
fn bin() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dot"));
    scrub_dot_env(&mut command);
    command
}

/// Fixture Git resolved from [`fixture_path`], the PATH the engine under
/// test runs with, so fixture and engine use the same Git binary.
fn fixture_git() -> Command {
    let path = fixture_path();
    let mut command = Command::new(dot_test_support::real_tool_in("git", &path));
    dot_test_support::isolate_git(&mut command).env("PATH", path);
    command
}

#[test]
fn native_update_flag_capture_does_not_mutate_parent_environment() {
    let _env = process_env_guard();
    // Provider `none` keeps `--force` on the native path. The explicit
    // embedded runtime must retain its process and repository contracts when
    // it re-execs the real binary.
    let parent = native_parent_snapshot();
    let client = stage_repos_client();
    let runtime = runtime_for_force_update(&client);
    let args = [
        OsString::from("update"),
        OsString::from("--quiet"),
        OsString::from("--force"),
    ];
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = dot::app::run(
        &runtime,
        &args,
        &mut dot::app::Streams::new(&mut stdout, &mut stderr),
    );

    assert_eq!(code, 0);
    assert_eq!(stdout, b"");
    assert_eq!(stderr, b"");
    assert_eq!(
        std::fs::read(client.home.join("tracked.txt")).unwrap(),
        b"v1\n"
    );
    assert_eq!(
        std::fs::read(client.overlay.join("tracked.txt")).unwrap(),
        b"v1\n"
    );
    assert_clean_checkout(&client, "alpha");
    assert_eq!(base_snapshot(&client), clean_checkout());
    assert!(!runtime.state_home().join("dot/update.lock").exists());
    assert_eq!(native_parent_snapshot(), parent);
}

#[test]
fn app_runs_concurrent_native_contexts_without_mutating_process_environment() {
    let _env = process_env_guard();
    // Two embedded Runtime calls must become separate `dot` processes. Their
    // fake PATH entries hold actual overlay workers at the same test seam;
    // differing TMPDIR/WSL values prove the child inherits its Runtime map,
    // never this test process's ambient environment.
    let parent = native_parent_snapshot();
    let first_client = stage_repos_client();
    let second_client = stage_repos_client();
    let first_state = first_client.scope.path().join("state");
    let second_state = second_client.scope.path().join("state");
    let barrier = first_client.scope.path().join("runtime-barrier");
    std::fs::create_dir_all(&barrier).expect("barrier dir");
    let first_tmp = first_client.scope.path().join("runtime-first-tmp");
    let second_tmp = second_client.scope.path().join("runtime-second-tmp");
    std::fs::create_dir_all(&first_tmp).expect("first tmp dir");
    std::fs::create_dir_all(&second_tmp).expect("second tmp dir");
    let first_bin = first_client.scope.path().join("runtime-first-bin");
    let second_bin = second_client.scope.path().join("runtime-second-bin");
    let first_trace = first_client.scope.path().join("runtime-first.trace");
    let second_trace = second_client.scope.path().join("runtime-second.trace");
    install_runtime_shims(&first_bin);
    install_runtime_shims(&second_bin);
    let first = runtime_for_native_update_with_process(
        &first_client,
        &first_state,
        &first_bin,
        &first_tmp,
        "first",
        Some("first-wsl"),
        &barrier,
        &first_trace,
    );
    let second = runtime_for_native_update_with_process(
        &second_client,
        &second_state,
        &second_bin,
        &second_tmp,
        "second",
        None,
        &barrier,
        &second_trace,
    );

    let run = |runtime: dot::app::Runtime| {
        thread::spawn(move || {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = dot::app::run(
                &runtime,
                &[OsString::from("update")],
                &mut dot::app::Streams::new(&mut stdout, &mut stderr),
            );
            (runtime, code, stdout, stderr)
        })
    };
    let first = run(first);
    let second = run(second);
    let ready = wait_for_runtime_workers(&barrier, &["first", "second"]);
    let scratch = [(&first_tmp, "first"), (&second_tmp, "second")]
        .into_iter()
        .all(|(root, _name)| {
            std::fs::read_dir(root).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().starts_with("dot."))
            })
        });
    std::fs::write(barrier.join("release"), b"release\n").expect("release workers");
    let first = first.join().expect("first native invocation");
    let second = second.join().expect("second native invocation");

    assert!(ready, "embedded Runtime children missed the Git barrier");
    assert!(
        scratch,
        "fleet scratch did not use both Runtime TMPDIR values"
    );
    for (name, trace, tmp, wsl) in [
        ("first", &first_trace, &first_tmp, "first-wsl"),
        ("second", &second_trace, &second_tmp, ""),
    ] {
        let trace = std::fs::read_to_string(trace).expect("runtime trace");
        assert!(
            trace.contains(&format!("{name}|git|{}|{wsl}", tmp.display())),
            "{name} git context: {trace}"
        );
        assert!(
            trace.contains(&format!("{name}|mv|{}|{wsl}", tmp.display())),
            "{name} mv context: {trace}"
        );
    }

    for (name, (runtime, code, stdout, stderr)) in [("first", first), ("second", second)] {
        assert_eq!(
            code,
            0,
            "{name} stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(
            !stdout.is_empty(),
            "{name} native update produced no stage output"
        );
        assert!(
            stderr.is_empty(),
            "{name} stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(
            runtime.state_home().join("dot").is_dir(),
            "{name} state root"
        );
        assert!(
            !runtime.state_home().join("dot/update.lock").exists(),
            "{name} released its own update lock"
        );
    }
    assert_eq!(native_parent_snapshot(), parent);
}

#[test]
fn embedded_runtime_reports_unresolvable_executable() {
    let env = std::env::vars_os().collect::<BTreeMap<_, _>>();
    let cwd = std::env::current_dir().expect("test cwd");
    let runtime = embedded_runtime(&env, &cwd, Path::new("/nonexistent/dot-runtime-child"));
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = dot::app::run(
        &runtime,
        &[OsString::from("help")],
        &mut dot::app::Streams::new(&mut stdout, &mut stderr),
    );
    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    assert_eq!(
        stderr,
        b"dot: cannot re-exec runtime executable: /nonexistent/dot-runtime-child\n"
    );
}

#[test]
fn embedded_runtime_requires_explicit_executable() {
    let env = std::env::vars_os().collect::<BTreeMap<_, _>>();
    let cwd = std::env::current_dir().expect("test cwd");
    let runtime = dot::app::Runtime::from_env(&env, &cwd).expect("embedded runtime");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = dot::app::run(
        &runtime,
        &[OsString::from("help")],
        &mut dot::app::Streams::new(&mut stdout, &mut stderr),
    );
    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    assert_eq!(stderr, b"dot: embedded runtime requires an executable\n");
}

#[test]
fn embedded_executable_rejects_relative_path() {
    let error = dot::app::RuntimeExecutable::new(PathBuf::from("dot"))
        .expect_err("relative executable must be rejected");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        error.to_string(),
        "dot runtime executable must be an absolute path"
    );
}

#[test]
fn help_constant_has_the_public_byte_contract() {
    assert_eq!(dot::cli::HELP, EXPECTED_HELP);
}

#[test]
fn binary_help_has_the_public_byte_contract() {
    let output = bin().arg("help").output().expect("run dot help");
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).expect("stdout UTF-8"),
        EXPECTED_HELP
    );
    assert!(output.stderr.is_empty());
}

#[test]
#[cfg(unix)]
fn informational_entry_stays_responsive_across_every_closed_stdio_mask() {
    let python = if Path::new("/usr/bin/python3").is_file() {
        PathBuf::from("/usr/bin/python3")
    } else {
        PathBuf::from("python3")
    };
    for mask in 1u8..8 {
        let descriptors = (0..=2)
            .filter(|descriptor| mask & (1 << descriptor) != 0)
            .map(|descriptor| descriptor.to_string())
            .collect::<Vec<_>>()
            .join(":");
        let mut command = Command::new(&python);
        scrub_dot_env(&mut command);
        command
            .args([
                "-c",
                "import os,sys;[os.close(int(fd)) for fd in sys.argv[1].split(':')];os.execv(sys.argv[2],[sys.argv[2],'help'])",
                &descriptors,
            ])
            .arg(env!("CARGO_BIN_EXE_dot"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let started = Instant::now();
        let status = command.status().expect("run Dot with closed stdio");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "closed stdio mask {mask:#05b} stranded the informational entry path"
        );
        let expected = if mask & (1 << libc::STDOUT_FILENO) != 0 {
            Some(1)
        } else {
            Some(0)
        };
        assert_eq!(status.code(), expected, "closed stdio mask {mask:#05b}");
    }

    let null = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
        .expect("open read-write null sink");
    let status = bin()
        .arg("help")
        .stdout(Stdio::from(null))
        .stderr(Stdio::null())
        .status()
        .expect("run Dot with an explicit read-write null sink");
    assert_eq!(
        status.code(),
        Some(0),
        "an explicit /dev/null stream was mistaken for a runtime placeholder"
    );
}

#[test]
#[cfg(unix)]
fn process_output_relay_drains_an_open_stream_when_the_other_was_closed() {
    const MODE: &str = "DOT_OUTPUT_RELAY_PARTIAL_STDIO_HELPER";
    const PAYLOAD: &[u8] = b"retained stderr payload\n";
    if std::env::var_os(MODE).is_some() {
        use std::io::Write as _;

        let relay = dot::cleanup::ProcessOutputRelay::start().expect("start output relay");
        let mut stdout = relay.stdout();
        let mut stderr = relay.stderr();
        stderr.write_all(PAYLOAD).expect("queue stderr payload");
        assert!(
            stdout.write_all(b"closed stdout").is_err(),
            "stdout was open despite the exec-boundary close"
        );
        drop(stdout);
        drop(stderr);
        assert_eq!(
            relay.finish(dot::cleanup::OutputDrain::UntilRead),
            dot::cleanup::ProcessOutputFinish::Complete,
            "healthy stderr relay did not drain"
        );
        std::process::exit(1);
    }

    let output = Command::new("sh")
        .args([
            "-c",
            "exec 1>&-; exec \"$1\" --exact process_output_relay_drains_an_open_stream_when_the_other_was_closed --nocapture",
            "closed-stdout",
        ])
        .arg(std::env::current_exe().expect("test binary"))
        .env(MODE, "1")
        .stdin(Stdio::null())
        .output()
        .expect("run partial-stdio helper");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output
            .stderr
            .windows(PAYLOAD.len())
            .any(|bytes| bytes == PAYLOAD),
        "queued stderr was discarded after a closed-stdout write: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[cfg(unix)]
fn process_output_relay_serializes_exactly_aliased_stdout_and_stderr() {
    const MODE: &str = "DOT_OUTPUT_RELAY_ALIAS_HELPER";
    if std::env::var_os(MODE).is_some() {
        use std::io::Write as _;

        let relay = dot::cleanup::ProcessOutputRelay::start().expect("start output relay");
        let mut stdout = relay.stdout();
        let mut stderr = relay.stderr();
        for _ in 0..256 {
            stdout.write_all(b"o").expect("write stdout record");
            stderr.write_all(b"e").expect("write stderr record");
        }
        drop(stdout);
        drop(stderr);
        assert_eq!(
            relay.finish(dot::cleanup::OutputDrain::UntilRead),
            dot::cleanup::ProcessOutputFinish::Complete,
            "output relay did not drain"
        );
        return;
    }

    use std::io::Read as _;

    let (reader, writer) = std::os::unix::net::UnixStream::pair().expect("output socket");
    let stderr = writer.try_clone().expect("duplicate exact output stream");
    let writer: std::os::fd::OwnedFd = writer.into();
    let stderr: std::os::fd::OwnedFd = stderr.into();
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([
            "--exact",
            "process_output_relay_serializes_exactly_aliased_stdout_and_stderr",
            "--nocapture",
        ])
        .env(MODE, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(writer))
        .stderr(Stdio::from(stderr));
    let mut child = command.spawn().expect("run exact-alias helper");
    drop(command);
    let reader = std::thread::spawn(move || {
        let mut reader = reader;
        let mut output = Vec::new();
        reader.read_to_end(&mut output).expect("read merged output");
        output
    });
    let status = child.wait().expect("wait exact-alias helper");
    // The helper has exited, so the merged stream is at EOF and the
    // join cannot block; capture the output before asserting so a
    // helper panic is visible instead of swallowed.
    let output = reader.join().expect("join merged-output reader");
    assert!(
        status.success(),
        "exact-alias helper failed: {status}; merged output:\n{}",
        String::from_utf8_lossy(&output)
    );
    assert!(
        output.windows(512).any(|bytes| bytes == b"oe".repeat(256)),
        "exactly aliased output lost or reordered payload: {} bytes",
        output.len()
    );
}

#[test]
#[cfg(unix)]
fn process_output_relay_does_not_inherit_unrelated_descriptors() {
    const MODE: &str = "DOT_OUTPUT_RELAY_FD_HELPER";
    const READY: &str = "DOT_OUTPUT_RELAY_FD_READY";
    if std::env::var_os(MODE).is_some() {
        let (mut reader, writer) = std::os::unix::net::UnixStream::pair().expect("sentinel pair");
        let relay = dot::cleanup::ProcessOutputRelay::start().expect("start output relay");
        drop(writer);
        reader
            .set_nonblocking(true)
            .expect("nonblocking sentinel reader");
        let eof_deadline = Instant::now() + Duration::from_millis(500);
        let mut byte = [0u8; 1];
        let mut eof = false;
        while Instant::now() < eof_deadline {
            match std::io::Read::read(&mut reader, &mut byte) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(_) => panic!("unexpected sentinel payload"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("sentinel read failed: {error}"),
            }
        }
        assert!(
            eof,
            "an output relay descendant retained an unrelated descriptor"
        );
        std::fs::write(std::env::var_os(READY).expect("ready path"), b"ready")
            .expect("publish relay readiness");
        assert_eq!(
            relay.finish(dot::cleanup::OutputDrain::UntilRead),
            dot::cleanup::ProcessOutputFinish::Complete
        );
        return;
    }

    let scope = TempDir::new("cli-output-relay-fd-scope").expect("fixture");
    let ready = scope.path().join("ready");
    let mut child = Command::new(std::env::current_exe().expect("test binary"));
    child
        .args([
            "--exact",
            "process_output_relay_does_not_inherit_unrelated_descriptors",
            "--nocapture",
        ])
        .env(MODE, "1")
        .env(READY, &ready)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = child.spawn().expect("spawn relay fd helper");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ready.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ready.exists(), "output relay helper did not start");
    assert!(child.wait().expect("wait relay fd helper").success());
}

#[test]
#[cfg(any(target_os = "linux", target_os = "android"))]
fn process_output_relay_dies_with_a_killed_parent_while_sink_is_full() {
    const MODE: &str = "DOT_OUTPUT_RELAY_PARENT_DEATH_HELPER";
    const READY: &str = "DOT_OUTPUT_RELAY_PARENT_DEATH_READY";
    if std::env::var_os(MODE).is_some() {
        use std::io::Write as _;

        let relay = dot::cleanup::ProcessOutputRelay::start().expect("start output relay");
        let mut output = relay.stdout();
        std::fs::write(std::env::var_os(READY).expect("ready path"), b"ready")
            .expect("publish relay readiness");
        let bytes = [b'x'; 512];
        loop {
            output.write_all(&bytes).expect("fill relay input");
        }
    }

    fn descendants(root: i32) -> Vec<i32> {
        let mut rows = Vec::new();
        for entry in std::fs::read_dir("/proc").expect("read proc") {
            let Ok(entry) = entry else { continue };
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            let Some(tail) = stat.rsplit_once(") ").map(|(_, tail)| tail) else {
                continue;
            };
            let Some(parent) = tail
                .split_whitespace()
                .nth(1)
                .and_then(|value| value.parse::<i32>().ok())
            else {
                continue;
            };
            rows.push((pid, parent));
        }
        let mut owned = vec![root];
        let mut changed = true;
        while changed {
            changed = false;
            for (pid, parent) in &rows {
                if owned.contains(parent) && !owned.contains(pid) {
                    owned.push(*pid);
                    changed = true;
                }
            }
        }
        owned.into_iter().filter(|pid| *pid != root).collect()
    }

    let scope = TempDir::new("cli-output-relay-parent-death").expect("fixture");
    let ready = scope.path().join("ready");
    let mut pipe = [-1; 2];
    assert_eq!(
        unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    // SAFETY: pipe2 returned two uniquely owned descriptors.
    let reader = unsafe { std::fs::File::from_raw_fd(pipe[0]) };
    // SAFETY: pipe2 returned two uniquely owned descriptors.
    let writer = unsafe { std::os::fd::OwnedFd::from_raw_fd(pipe[1]) };
    let mut competing_writer = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(format!("/proc/self/fd/{}", writer.as_raw_fd()))
        .expect("independent competing pipe writer");
    let mut child = Command::new(std::env::current_exe().expect("test binary"));
    child
        .args([
            "--exact",
            "process_output_relay_dies_with_a_killed_parent_while_sink_is_full",
        ])
        .env(MODE, "1")
        .env(READY, &ready)
        .stdin(Stdio::null())
        .stdout(Stdio::from(writer))
        .stderr(Stdio::null());
    let mut child = child.spawn().expect("spawn blocked output relay helper");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ready.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ready.exists(), "blocked output relay helper did not start");
    let bytes = [b'x'; 4096];
    loop {
        match std::io::Write::write(&mut competing_writer, &bytes) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("fill competing sink writer: {error}"),
        }
    }
    drop(competing_writer);
    let descendant_deadline = Instant::now() + Duration::from_secs(2);
    let relay_pids = loop {
        let observed = descendants(child.id() as i32);
        if observed.len() >= 2 || Instant::now() >= descendant_deadline {
            break observed;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        relay_pids.len() >= 2,
        "watchdog/relay children were not visible"
    );
    let pidfds = relay_pids
        .iter()
        .map(|pid| {
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, *pid, 0) } as i32;
            assert!(fd >= 0, "pin relay identity {pid}");
            (*pid, fd)
        })
        .collect::<Vec<_>>();
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGKILL) }, 0);
    let _ = child.wait();
    drop(reader);
    for (pid, pidfd) in pidfds {
        let mut pollfd = libc::pollfd {
            fd: pidfd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pollfd, 1, 3000) } > 0;
        if !ready {
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd,
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            }
        }
        unsafe { libc::close(pidfd) };
        assert!(
            ready,
            "output relay descendant {pid} survived parent SIGKILL"
        );
    }
}

#[test]
fn binary_default_command_is_help() {
    let output = bin().output().expect("run dot");
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).expect("stdout UTF-8"),
        EXPECTED_HELP
    );
}

#[test]
fn binary_version_shape() {
    for flag in ["version", "--version"] {
        let output = bin().arg(flag).output().expect("run dot version");
        assert!(output.status.success(), "flag: {flag}");
        let stdout = String::from_utf8(output.stdout).expect("stdout UTF-8");
        assert_eq!(
            stdout,
            format!(
                "dot {} (config 1; extensions 1; library 1)\n",
                env!("DOT_BUILD_VERSION")
            ),
            "flag {flag}"
        );
        assert!(output.stderr.is_empty(), "flag: {flag}");
    }
}

#[test]
fn binary_version_is_stable_across_aliases() {
    let version = bin().arg("version").output().expect("run dot version");
    let flag = bin().arg("--version").output().expect("run dot --version");
    assert_eq!(version.status.code(), Some(0));
    assert_eq!(flag.status.code(), Some(0));
    assert_eq!(version.stdout, flag.stdout);
    assert!(version.stderr.is_empty());
    assert!(flag.stderr.is_empty());
}

#[test]
fn binary_unknown_command_has_the_public_error_contract() {
    let scope = TempDir::new("unknown-command").expect("fixture");
    let home = scope.path().join("home");
    let state = scope.path().join("state");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&state).expect("state");
    let output = bin()
        .arg("frobnicate")
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", fixture_path())
        .env("HOME", &home)
        .env("XDG_STATE_HOME", &state)
        .env("DOT_SOURCE_ROOT", env!("CARGO_MANIFEST_DIR"))
        .current_dir(&home)
        .output()
        .expect("run dot frobnicate");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).expect("stderr UTF-8"),
        "dot: unknown command: frobnicate\n"
    );
}

/// A connection that is full from the start, so everything Dot prints is still
/// queued when its command has ended. Returns the reader, the child's end and
/// the number of bytes that fill it.
#[cfg(unix)]
fn full_sink() -> (
    std::os::unix::net::UnixStream,
    std::os::unix::net::UnixStream,
    usize,
) {
    use std::io::Write as _;

    let (reader, mut writer) = std::os::unix::net::UnixStream::pair().expect("output pair");
    // Now, because Darwin refuses it once the other end is closed.
    reader
        .set_read_timeout(Some(Duration::from_secs(60)))
        .expect("bounded reader");
    writer.set_nonblocking(true).expect("nonblocking sink");
    let mut filled = 0;
    // Single bytes at the end: a sink can refuse a block and still have room.
    for block in [4096, 1] {
        loop {
            match writer.write(&vec![b'x'; block]) {
                Ok(count) => filled += count,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                // Darwin's name for the same state.
                Err(error) if error.raw_os_error() == Some(libc::ENOBUFS) => break,
                Err(error) => panic!("fill the sink: {error}"),
            }
        }
    }
    writer.set_nonblocking(false).expect("blocking sink");
    (reader, writer, filled)
}

/// `dot frobnicate` with its message going to `stderr`.
#[cfg(unix)]
fn unknown_command(scope: &Path, stderr: std::os::unix::net::UnixStream) -> std::process::Child {
    let mut command = bin();
    command
        .arg("frobnicate")
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", fixture_path())
        .env("HOME", scope)
        .env("XDG_STATE_HOME", scope)
        .env("DOT_SOURCE_ROOT", env!("CARGO_MANIFEST_DIR"))
        .current_dir(scope)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::os::fd::OwnedFd::from(stderr)));
    command.spawn().expect("run dot frobnicate")
}

/// Wait for `child`, or stop it after `limit`.
#[cfg(unix)]
fn wait_within(
    child: &mut std::process::Child,
    limit: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().expect("wait for Dot") {
            return Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Longer than Dot waits for a reader after a cancelled command.
#[cfg(unix)]
const READER_PAUSE: Duration = Duration::from_millis(2500);

#[test]
#[cfg(unix)]
fn output_waits_for_a_reader_that_pauses_after_the_command_ended() {
    use std::io::Read as _;

    let scope = TempDir::new("paused-reader").expect("fixture");
    let (mut reader, writer, filled) = full_sink();
    let mut child = unknown_command(scope.path(), writer);
    thread::sleep(READER_PAUSE);
    let early = child.try_wait().expect("look at Dot");
    let mut output = Vec::new();
    reader.read_to_end(&mut output).expect("read the output");
    let status = wait_within(&mut child, Duration::from_secs(30));
    assert_eq!(
        String::from_utf8_lossy(&output[filled..]),
        "dot: unknown command: frobnicate\n"
    );
    assert_eq!(early, None, "Dot ended before its output was read");
    assert_eq!(status.and_then(|status| status.code()), Some(1));
}

#[test]
#[cfg(unix)]
fn output_stops_waiting_when_the_reader_goes_away() {
    let scope = TempDir::new("gone-reader").expect("fixture");
    let (reader, writer, _) = full_sink();
    let mut child = unknown_command(scope.path(), writer);
    thread::sleep(READER_PAUSE);
    drop(reader);
    let status = wait_within(&mut child, Duration::from_secs(30)).expect("Dot kept waiting");
    assert_eq!(status.code(), Some(1));
}

#[test]
#[cfg(unix)]
fn a_stuck_reader_does_not_hold_a_command_that_was_stopped() {
    const MODE: &str = "DOT_OUTPUT_RELAY_STOPPED_HELPER";
    if std::env::var_os(MODE).is_some() {
        use std::io::Write as _;

        let relay = dot::cleanup::ProcessOutputRelay::start().expect("start output relay");
        let mut stderr = relay.stderr();
        stderr.write_all(b"stopped\n").expect("queue the message");
        drop(stderr);
        let finish = relay.finish(dot::cleanup::OutputDrain::for_status(130, false));
        std::process::exit(dot::cleanup::process_output_status(130, finish));
    }

    let (reader, writer, _) = full_sink();
    let mut child = Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "a_stuck_reader_does_not_hold_a_command_that_was_stopped",
            "--nocapture",
        ])
        .env(MODE, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::os::fd::OwnedFd::from(writer)))
        .spawn()
        .expect("run the helper");
    // Half of what a reader gets after a command that ended by itself.
    let status = wait_within(&mut child, Duration::from_secs(30));
    drop(reader);
    assert_eq!(status.and_then(|status| status.code()), Some(130));
}

#[test]
#[cfg(unix)]
fn a_signal_ends_the_wait_for_a_reader() {
    use std::io::Read as _;
    use std::os::unix::process::ExitStatusExt as _;

    let scope = TempDir::new("signalled-reader").expect("fixture");
    let (mut reader, writer, _) = full_sink();
    let mut child = unknown_command(scope.path(), writer);
    thread::sleep(READER_PAUSE);
    // SAFETY: the unreaped child of this test.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let status = wait_within(&mut child, Duration::from_secs(30)).expect("Dot kept waiting");
    // On a very busy host the signal can come before Dot handles any.
    assert!(
        status.code() == Some(128 + libc::SIGTERM) || status.signal() == Some(libc::SIGTERM),
        "{status}"
    );
    // The relay holds the only other copy of the child's end.
    let ended = reader.read_to_end(&mut Vec::new());
    assert!(ended.is_ok(), "the output relay outlived Dot: {ended:?}");
}

#[test]
fn binary_help_flags_have_the_public_byte_contract() {
    for flag in ["-h", "--help"] {
        let output = bin().arg(flag).output().expect("run dot flag");
        assert!(output.status.success(), "flag: {flag}");
        assert_eq!(
            String::from_utf8(output.stdout).expect("stdout UTF-8"),
            EXPECTED_HELP,
            "flag: {flag}"
        );
        assert!(output.stderr.is_empty(), "flag: {flag}");
    }
}

#[test]
fn update_passes_flag_exports_to_child_without_mutating_parent() {
    let _env = process_env_guard();
    // The parsed flag values reach the native engine, which then runs for real
    // — exit `0` on the empty-HOME fixture, never the interim
    // diagnostic. The same exports must not leak back into this test
    // process, which may construct another runtime immediately.
    use dot::cli::run;
    use std::ffi::OsString;
    let keys = [
        "DOT_QUIET",
        "SHDEPS_QUIET",
        "DOT_FORCE",
        "SHDEPS_FORCE",
        "DOT_VERBOSE",
        "SHDEPS_LOG_LEVEL",
        "DOT_OVERLAY_LINKS_FROZEN",
        "HOME",
        "XDG_STATE_HOME",
        "XDG_CONFIG_HOME",
        "DOT_SOURCE_ROOT",
        "DOT_BASH",
        "DOT_UPDATE_LOCK_TOKEN",
    ];
    let saved: Vec<(String, Option<OsString>)> = keys
        .iter()
        .map(|key| (key.to_string(), std::env::var_os(key)))
        .collect();
    // Any other inherited control (a policy, an expected re-exec revision)
    // would steer this in-process run; hide it for each case.
    let ambient: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(key, _)| steers_dot(key) && !keys.iter().any(|known| key == known))
        .collect();
    let restore = || {
        // `unsafe` in edition 2024; the case is the only writer of
        // these keys while it runs, and it restores entry state.
        unsafe {
            for (key, value) in &saved {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
            for (key, value) in &ambient {
                std::env::set_var(key, value);
            }
        }
    };
    let cases = [
        (&["update", "--cron"][..], true),
        (&["pull", "-f", "--verbose"][..], false),
        (&["update", "--quiet", "-x"][..], true),
    ];
    for (argv, quiet) in cases {
        let home = TempDir::new("cli-update-home").expect("isolated home");
        let state = TempDir::new("cli-update-state").expect("isolated state");
        unsafe {
            for key in keys {
                std::env::remove_var(key);
            }
            for (key, _) in &ambient {
                std::env::remove_var(key);
            }
            std::env::set_var("DOT_OVERLAY_LINKS_FROZEN", "1");
            std::env::set_var("HOME", home.path());
            std::env::set_var("XDG_STATE_HOME", state.path());
            std::env::set_var("XDG_CONFIG_HOME", "");
            std::env::set_var("DOT_SOURCE_ROOT", env!("CARGO_MANIFEST_DIR"));
        }
        let owned: Vec<OsString> = argv.iter().map(OsString::from).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let before: Vec<(&str, Option<OsString>)> = keys
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        let code = run(owned, &mut out, &mut err);
        let after: Vec<(&str, Option<OsString>)> = keys
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        restore();
        // An empty HOME has no base repo and nothing to converge, so the
        // command reports success without an interim diagnostic.
        assert_eq!(code, 0, "argv: {argv:?}");
        assert!(err.is_empty(), "argv: {argv:?}");
        assert!(
            !out.windows(19).any(|w| w == b"not yet implemented"),
            "argv: {argv:?}"
        );
        if quiet {
            assert!(out.is_empty(), "argv: {argv:?}");
        } else {
            assert!(
                out.windows(17).any(|w| w == b"Reload your shell"),
                "argv: {argv:?}"
            );
        }
        assert_eq!(after, before, "argv: {argv:?} leaked command environment");
    }
    restore();
}

/// Run the binary with an isolated home, state directory, environment, and
/// working directory.
fn isolated_run(
    home: &TempDir,
    state: &TempDir,
    argv: &[&str],
    extra: &[(&str, &str)],
) -> std::process::Output {
    let mut cmd = bin();
    for arg in argv {
        cmd.arg(arg);
    }
    init_env(&mut cmd, home, state);
    for (key, value) in extra {
        cmd.env(key, value);
    }
    cmd.current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.output().expect("run bin/dot")
}

/// Set fixture trust modes explicitly instead of depending on ambient umask.
#[cfg(unix)]
fn seal(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("seal fixture");
}

#[test]
fn doctor_empty_home_reports_the_missing_client() {
    // No client checkout: the base-repo check fails, so doctor
    // reports the failure rows and exits 1 — nothing to stage.
    let home = TempDir::new("cli-doctor-empty").expect("fixture home");
    let state = TempDir::new("cli-doctor-empty-state").expect("fixture state");
    let output = isolated_run(&home, &state, &["doctor"], &[]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "doctor must fail without a client: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("client repository is missing"),
        "doctor names the missing client: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(output.stderr.is_empty(), "doctor is silent on stderr");
}

#[test]
fn doctor_help_prints_usage_without_running_checks() {
    // `dot doctor --help` used to ignore its arguments and run every check.
    // Help is settled before the config loads, so a broken config cannot
    // hide it.
    let home = TempDir::new("cli-doctor-help").expect("fixture home");
    let state = TempDir::new("cli-doctor-help-state").expect("fixture state");
    std::fs::create_dir_all(home.path().join(".config/dot")).expect("config dir");
    std::fs::write(home.path().join(".config/dot/config"), b"version=99\n").expect("config");
    for argv in [
        &["doctor", "--help"][..],
        &["doctor", "-h"],
        &["doctor", "x", "-h"],
    ] {
        let output = isolated_run(&home, &state, argv, &[]);
        assert_eq!(output.status.code(), Some(0), "{argv:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            dot::doctor::USAGE,
            "{argv:?}"
        );
        assert!(output.stderr.is_empty(), "{argv:?}: {:?}", output.stderr);
    }
}

#[test]
fn doctor_rejects_arguments_it_does_not_take() {
    let home = TempDir::new("cli-doctor-args").expect("fixture home");
    let state = TempDir::new("cli-doctor-args-state").expect("fixture state");
    let output = isolated_run(&home, &state, &["doctor", "--verbose"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        output.stdout.is_empty(),
        "no checks ran: {:?}",
        output.stdout
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "dot doctor: unexpected argument: --verbose\nRun `dot doctor --help` for usage.\n"
    );
}

#[test]
fn doctor_help_and_argument_errors_still_run_the_reexec_guard_first() {
    // The re-exec guard precedes every command: a provider continuation
    // that landed on the wrong generation must report that, not usage.
    let home = TempDir::new("cli-doctor-reexec").expect("fixture home");
    let state = TempDir::new("cli-doctor-reexec-state").expect("fixture state");
    let expected = [("DOT_REEXEC_EXPECTED_REVISION", "0".repeat(40))];
    let extra: Vec<(&str, &str)> = expected.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let guarded = isolated_run(&home, &state, &["version"], &extra);
    assert_ne!(guarded.status.code(), Some(0), "the guard must refuse");
    for argv in [&["doctor", "--help"][..], &["doctor", "--bogus"]] {
        let output = isolated_run(&home, &state, argv, &extra);
        assert_eq!(output.status.code(), guarded.status.code(), "{argv:?}");
        assert!(output.stdout.is_empty(), "{argv:?}: {:?}", output.stdout);
        assert_eq!(output.stderr, guarded.stderr, "{argv:?}");
    }
}

/// Initialized file:// client for the doctor pass/extension rows.
fn stage_doctor_client() -> (TempDir, TempDir, TempDir) {
    let scope = TempDir::new("cli-doctor-origin").expect("origin scope");
    let (origin, _seed, _branch) = seed_bare_origin(scope.path(), "dotfiles");
    let home = TempDir::new("cli-doctor-client").expect("fixture home");
    let state = TempDir::new("cli-doctor-client-state").expect("fixture state");
    let url = format!("file://{}", origin.display());
    let staged = isolated_run(&home, &state, &["init", "--yes", &url], &[]);
    assert_eq!(
        staged.status.code(),
        Some(0),
        "init stages the client: {}",
        String::from_utf8_lossy(&staged.stderr),
    );
    (scope, home, state)
}

#[test]
fn doctor_initialized_client_reports_no_failures() {
    // Healthy client, no extensions: warnings stay (the worktree
    // checkout is outside the managed locations), failures clear,
    // exit 0.
    let (_scope, home, state) = stage_doctor_client();
    let output = isolated_run(&home, &state, &["doctor"], &[]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "doctor passes on a healthy client: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("0 failed"),
        "doctor reports zero failures: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(
        output.stderr.is_empty(),
        "passing doctor is silent on stderr"
    );
}

/// Home whose overlay resolution fails: the dispatcher prints the
/// resolve warning on stderr, then doctor still runs (`|| true`)
/// while test refuses (`|| return 1`).
fn stage_bad_descriptor() -> (TempDir, TempDir) {
    let home = TempDir::new("cli-bad-desc").expect("fixture home");
    let state = TempDir::new("cli-bad-desc-state").expect("fixture state");
    let confd = home.path().join(".config/dot/overlays.d");
    std::fs::create_dir_all(&confd).expect("overlay conf dir");
    std::fs::write(home.path().join(".config/dot/config"), b"version=1\n").expect("config");
    std::fs::write(confd.join("90-bad.conf"), b"url=x\nsync=hg\n").expect("bad descriptor");
    (home, state)
}

#[test]
fn doctor_resolve_failure_reports_the_warning_and_continues() {
    let (home, state) = stage_bad_descriptor();
    let output = isolated_run(&home, &state, &["doctor"], &[]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "doctor still reports its checks: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unknown sync value: hg"),
        "doctor prints the resolve warning: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("dot runtime"),
        "doctor still ran: {}",
        String::from_utf8_lossy(&output.stdout),
    );
}

#[test]
fn test_resolve_failure_stops_before_running_suites() {
    let (home, state) = stage_bad_descriptor();
    let output = isolated_run(&home, &state, &["test"], &[]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "test refuses without resolution: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        output.stdout.is_empty(),
        "refused test prints nothing on stdout"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unknown sync value: hg"),
        "test prints the resolve warning: {}",
        String::from_utf8_lossy(&output.stderr),
    );
}

/// One failing doctor extension on an initialized client (0700 extension
/// directories, sealed scripts, explicit extension config). The worker failure marks
/// `status=1`, so doctor exits 1 after the core rows.
fn stage_doctor_extension(home: &TempDir) {
    let extd = home.path().join("extensions/doctor.d");
    std::fs::create_dir_all(home.path().join(".config/dot")).expect("config dir");
    std::fs::create_dir_all(&extd).expect("extension dir");
    std::fs::write(
        home.path().join(".config/dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndependency_provider=none\n",
    )
    .expect("extension config");
    std::fs::write(
        extd.join("20-failing.sh"),
        b"doctor() {\n  dot_doctor_fail 'expected extension failure' 'fixture failure'\n  return 1\n}\n",
    )
    .expect("failing extension");
    #[cfg(unix)]
    {
        seal(&home.path().join("extensions"), 0o700);
        seal(&extd, 0o700);
        seal(&extd.join("20-failing.sh"), 0o644);
    }
}

#[test]
fn doctor_extension_failure_is_aggregated() {
    let (_scope, home, state) = stage_doctor_client();
    stage_doctor_extension(&home);
    let output = isolated_run(&home, &state, &["doctor"], &[]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "doctor aggregates the extension failure: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("expected extension failure"),
        "doctor carries the extension record: {}",
        String::from_utf8_lossy(&output.stdout),
    );
}

#[test]
fn test_help_has_the_public_byte_contract() {
    let home = TempDir::new("cli-test-help").expect("fixture home");
    let state = TempDir::new("cli-test-help-state").expect("fixture state");
    let output = isolated_run(&home, &state, &["test", "--help"], &[]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "usage: dot test [-s|--sequential] [-v|--verbose] [-j N|--jobs N] [-l|--list] [name ...]\n\
         \n\
         Set DOT_TEST_INCLUDE_PROVIDER=1 to include the provider suite in an\n\
         unfiltered run. Select `dot` by name to run only the provider suite.\n\
         \n\
         On Termux, suites run one at a time unless -j or DOT_TEST_JOBS names\n\
         a job count.\n",
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn test_unknown_option_has_the_public_error_contract() {
    let home = TempDir::new("cli-test-opt").expect("fixture home");
    let state = TempDir::new("cli-test-opt-state").expect("fixture state");
    let output = isolated_run(&home, &state, &["test", "--bogus"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"unknown option: --bogus\n");
}

#[test]
fn test_list_prints_discovered_suites() {
    // No suites configured: only the provider identity lists.
    let home = TempDir::new("cli-test-list").expect("fixture home");
    let state = TempDir::new("cli-test-list-state").expect("fixture state");
    let output = isolated_run(&home, &state, &["test", "-l"], &[]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"dot\n");
    assert!(output.stderr.is_empty());
}

/// Local `*-test` suites for the propagation rows: one passing
/// (`complete` record, exit 0), one failing (exit 3, no record).
/// Discovery runs through `DOT_TEST_TESTS_DIR`, so no client
/// checkout is needed; the scope lives in an exec-capable dir (the
/// system temp dir may be `noexec`) with sealed modes.
struct SuiteFixture {
    /// Temp scope owning every path below (held for the test).
    #[allow(dead_code)]
    scope: TempDir,
    dir: PathBuf,
}

fn stage_suites() -> SuiteFixture {
    let scope = TempDir::new_exec("cli-test-suites").expect("suite scope");
    let dir = scope.path().join("suites");
    std::fs::create_dir_all(&dir).expect("suite dir");
    dot_test_support::install_fixture_executable(
        dir.join("pass-test"),
        b"#!/usr/bin/env bash\nprintf 'complete\\t0\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"\nexit 0\n",
        0o755,
    )
    .expect("pass suite");
    dot_test_support::install_fixture_executable(
        dir.join("fail-test"),
        b"#!/usr/bin/env bash\nexit 3\n",
        0o755,
    )
    .expect("fail suite");
    #[cfg(unix)]
    seal(&dir, 0o700);
    SuiteFixture { scope, dir }
}

/// Scrub suite elapsed marks (` (0s)`, ` (12s)`) from one stream
/// before asserting a literal stream contract. The digit run keeps `(1 total)`-style clauses
/// (digits followed by a space, never `s)`) intact.
fn scrub_elapsed(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let mut end = index + 2;
        while bytes.get(end).is_some_and(|byte| byte.is_ascii_digit()) {
            end += 1;
        }
        let mark = bytes.get(index) == Some(&b' ')
            && bytes.get(index + 1) == Some(&b'(')
            && end > index + 2
            && bytes.get(end) == Some(&b's')
            && bytes.get(end + 1) == Some(&b')');
        if mark {
            out.extend_from_slice(b" (Ns)");
            index = end + 2;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    out
}

#[test]
fn scrub_elapsed_keeps_counts_but_not_wall_clock() {
    assert_eq!(
        scrub_elapsed("  ✓ pass-test (0s)\nSuites: 1 passed (1 total)\n".as_bytes()),
        "  ✓ pass-test (Ns)\nSuites: 1 passed (1 total)\n".as_bytes(),
    );
    assert_eq!(
        scrub_elapsed("  ✗ fail-test (12s)\n".as_bytes()),
        "  ✗ fail-test (Ns)\n".as_bytes(),
    );
    assert_eq!(scrub_elapsed(b"no marks here\n"), b"no marks here\n");
}

#[test]
fn test_suite_pass_reports_success() {
    // `DOT_TEST_NO_COLOR=1` selects deterministic plain rendering.
    let fixture = stage_suites();
    let home = TempDir::new("cli-test-pass").expect("fixture home");
    let state = TempDir::new("cli-test-pass-state").expect("fixture state");
    let dir = fixture.dir.to_string_lossy().into_owned();
    let extra = [
        ("DOT_TEST_NO_COLOR", "1"),
        ("DOT_TEST_TESTS_DIR", dir.as_str()),
    ];
    let output = isolated_run(&home, &state, &["test", "-s", "pass"], &extra);
    assert_eq!(
        output.status.code(),
        Some(0),
        "passing suite: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let expected = "\ndot test\n\n\nRunning 1 test suites...\n\n── pass-test ──\n  ✓ pass-test (Ns)\n════════════════════════════════\n✓ Suites: 1 passed (1 total)\n════════════════════════════════\n";
    assert_eq!(scrub_elapsed(&output.stdout), expected.as_bytes());
    assert_eq!(output.stderr, b"");
}

#[test]
fn test_suite_failure_reports_failure() {
    let fixture = stage_suites();
    let home = TempDir::new("cli-test-fail").expect("fixture home");
    let state = TempDir::new("cli-test-fail-state").expect("fixture state");
    let dir = fixture.dir.to_string_lossy().into_owned();
    let extra = [
        ("DOT_TEST_NO_COLOR", "1"),
        ("DOT_TEST_TESTS_DIR", dir.as_str()),
    ];
    let output = isolated_run(&home, &state, &["test", "-s", "fail"], &extra);
    assert_eq!(
        output.status.code(),
        Some(1),
        "failing suite: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let expected = "\ndot test\n\n\nRunning 1 test suites...\n\n── fail-test ──\n  ✗ fail-test (Ns)\n════════════════════════════════\n✗ Suites: 0 passed, 1 failed (1 total)\n════════════════════════════════\nFailed: fail-test\n";
    assert_eq!(scrub_elapsed(&output.stdout), expected.as_bytes());
    assert_eq!(output.stderr, b"");
}

#[test]
fn binary_doctor_test_wired_past_interim() {
    // Slice 83: the interim set is empty — every `Command` variant
    // has a dedicated arm in `run`, so no known command may report
    // "not yet implemented" (routing finality is pinned by
    // the dispatch tests and the end-to-end rows above). This smoke asserts the diagnostic is gone
    // on the cheapest deterministic rows.
    let home = TempDir::new("cli-wired").expect("fixture home");
    let state = TempDir::new("cli-wired-state").expect("fixture state");
    for argv in [&["test", "--help"][..], &["test", "--bogus"][..]] {
        let output = isolated_run(&home, &state, argv, &[]);
        let combined = [output.stdout.as_slice(), output.stderr.as_slice()].concat();
        assert!(
            !combined.windows(19).any(|w| w == b"not yet implemented"),
            "argv: {argv:?}",
        );
    }
    let output = isolated_run(&home, &state, &["doctor"], &[]);
    let combined = [output.stdout.as_slice(), output.stderr.as_slice()].concat();
    assert!(
        !combined.windows(19).any(|w| w == b"not yet implemented"),
        "doctor is wired",
    );
}

/// `dot init` under a controlled client: a cleared environment plus a
/// temporary home/state pair, so rows never touch the developer's own
/// checkout, provider state, or ambient variables.
fn init_env(cmd: &mut Command, home: &TempDir, state: &TempDir) {
    let repo = env!("CARGO_MANIFEST_DIR");
    let path = fixture_path();
    let tmpdir = std::env::var_os("TMPDIR")
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/tmp"));
    // One `.env` per variable (never `.envs`).
    cmd.env_clear()
        .env("LC_ALL", "C")
        .env("PATH", &path)
        .env("TMPDIR", &tmpdir)
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", state.path())
        .env("DOT_SOURCE_ROOT", repo)
        .current_dir(home.path());
    isolate_git_config(cmd);
}

/// The Rust binary's `init` with a controlled client.
fn init_bin(home: &TempDir, state: &TempDir) -> Command {
    let mut cmd = bin();
    init_env(&mut cmd, home, state);
    cmd
}

#[test]
fn binary_init_help_has_the_public_byte_contract() {
    let home = TempDir::new("cli-init-help").expect("test home");
    let state = TempDir::new("cli-init-help-state").expect("test state");
    assert_eq!(dot::init_client_adopt::usage(), EXPECTED_INIT_USAGE);
    for argv in [vec!["init", "--help"], vec!["init", "-h"]] {
        let output = init_bin(&home, &state)
            .args(argv)
            .output()
            .expect("init help");
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(output.stdout, EXPECTED_INIT_USAGE);
        assert!(output.stderr.is_empty());
    }
    let rust = init_bin(&home, &state)
        .args(["init", "--help"])
        .output()
        .expect("run dot init --help");
    assert_eq!(rust.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(rust.stdout).expect("stdout UTF-8"),
        std::str::from_utf8(EXPECTED_INIT_USAGE).expect("literal init usage UTF-8")
    );
    assert!(rust.stderr.is_empty());
}

#[test]
fn binary_init_early_paths_have_expected_statuses() {
    // Parsing, mode gates, the provider gate, and the resolvable
    // failures: none reach convergence (`--bogus` exits `1`, while
    // incomplete usage exits `2`).
    let home = TempDir::new("cli-init-early").expect("test home");
    let state = TempDir::new("cli-init-early-state").expect("test state");
    for (argv, code) in [
        (vec!["init", "--bogus"], 1),
        (vec!["init"], 2),
        (vec!["init", "--branch"], 2),
        (vec!["init", "--status", "some-origin"], 2),
        (vec!["init", "--status"], 0),
        (vec!["init", "--branch", "main", "notaurl"], 1),
        (vec!["init", "--branch", "bad..name", "notaurl"], 1),
    ] {
        let output = init_bin(&home, &state)
            .args(&argv)
            .output()
            .expect("init row");
        assert_eq!(output.status.code(), Some(code), "argv: {argv:?}");
    }
}

#[test]
fn binary_init_early_codes_have_expected_streams() {
    let home = TempDir::new("cli-init-codes").expect("fixture home");
    let state = TempDir::new("cli-init-codes-state").expect("fixture state");
    let cases: &[(&[&str], i32, &[u8])] = &[
        (
            &["init", "--bogus"],
            1,
            b"dot init: unknown option: --bogus\n",
        ),
        (&["init", "--branch"], 2, b""),
        (&["init", "--status"], 0, b""),
    ];
    for (argv, code, stderr) in cases {
        let rust = init_bin(&home, &state)
            .args(*argv)
            .output()
            .expect("run dot init");
        assert_eq!(rust.status.code(), Some(*code), "argv: {argv:?}");
        assert_eq!(rust.stderr, *stderr, "argv: {argv:?}");
    }
    let rust = init_bin(&home, &state)
        .args(["init", "--status"])
        .output()
        .expect("run dot init --status");
    assert_eq!(
        rust.stdout,
        b"initialization: not started\n".to_vec(),
        "status report"
    );
}

#[test]
fn binary_init_rollback_without_a_transaction_is_rejected() {
    let rust_home = TempDir::new("cli-init-rb").expect("rust home");
    let rust_state = TempDir::new("cli-init-rb-state").expect("rust state");
    let rust = init_bin(&rust_home, &rust_state)
        .args(["init", "--rollback"])
        .stdin(Stdio::null())
        .output()
        .expect("run dot init --rollback");
    assert_eq!(rust.status.code(), Some(1));
    assert!(rust.stdout.is_empty());
    assert_eq!(
        rust.stderr,
        b"dot init: no recoverable transaction\n".to_vec()
    );
}

#[test]
fn binary_init_rollback_after_status_waits_for_the_update_lock() {
    // The last mode flag wins: this rolls back, so it must not run while
    // another command holds the update lock.
    let home = TempDir::new("cli-init-rb-lock").expect("home");
    let state = TempDir::new("cli-init-rb-lock-state").expect("state");
    let log = dot::log::Log::new(false, false);
    let guard = dot::update_lock::acquire(state.path(), false, &log, None, &mut Vec::new())
        .expect("hold the update lock");
    let output = init_bin(&home, &state)
        .args(["init", "--status", "--rollback"])
        .stdin(Stdio::null())
        .output()
        .expect("run dot init --status --rollback");
    drop(guard);
    assert_eq!(
        output.status.code(),
        Some(dot::update_lock::EXIT_LOCK_BUSY),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
fn poison_curl(scope: &Path) -> (OsString, PathBuf) {
    let poison_dir = scope.join("poison-path");
    let record = scope.join("provider-invoked");
    std::fs::create_dir_all(&poison_dir).expect("poison path");
    let executable = poison_dir.join("curl");
    dot_test_support::install_fixture_executable(
        &executable,
        format!(
            "#!/bin/sh\nprintf invoked >'{}'\nexit 97\n",
            record.display()
        ),
        0o755,
    )
    .expect("install poison curl");
    let mut path = poison_dir.into_os_string();
    path.push(":");
    path.push(fixture_path());
    (path, record)
}

#[cfg(unix)]
#[test]
fn binary_init_fresh_converges_natively() {
    let scope = TempDir::new("cli-init-native-origin").expect("origin scope");
    let (origin, seed, branch) = seed_bare_origin(scope.path(), "dotfiles");
    std::fs::create_dir_all(seed.join(".config/dot")).expect("config parent");
    seed_advance(
        &seed,
        ".config/dot/config",
        b"version=1\ndependency_provider=shdeps\n",
    );
    let home = TempDir::new("cli-init-native-home").expect("home");
    let state = TempDir::new("cli-init-native-state").expect("state");
    let url = format!("file://{}", origin.display());
    let (path, poison_record) = poison_curl(scope.path());

    let output = init_bin(&home, &state)
        .args(["init", "--yes", "--branch", &branch, &url])
        .env("DOT_INIT_SKIP_PROVIDER", "1")
        .env("DOT_BASH", "/definitely/missing/fallback")
        .env("PATH", &path)
        .output()
        .expect("run native init");

    assert_eq!(
        output.status.code(),
        Some(0),
        "native init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("converge is not yet implemented"),
        "pending convergence escaped: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(state.path().join("dot/init/completed").is_file());
    assert!(!state.path().join("dot/init/transaction").exists());
    assert!(!poison_record.exists(), "Shdeps provider was not skipped");
    let first_home = semantic_tree(home.path(), true);
    let first_state = semantic_tree(state.path(), false);

    for argv in [
        vec!["init", "--yes", "--branch", &branch, &url],
        vec!["update"],
    ] {
        let repeated = init_bin(&home, &state)
            .args(&argv)
            .env("DOT_INIT_SKIP_PROVIDER", "1")
            .env("DOT_BASH", "/definitely/missing/fallback")
            .env("PATH", &path)
            .output()
            .expect("repeat native convergence");
        assert_eq!(
            repeated.status.code(),
            Some(0),
            "repeat {argv:?} failed: {}",
            String::from_utf8_lossy(&repeated.stderr)
        );
    }
    assert_eq!(semantic_tree(home.path(), true), first_home);
    assert_eq!(semantic_tree(state.path(), false), first_state);
    assert!(!poison_record.exists(), "repeat invoked Shdeps provider");
}

#[cfg(unix)]
#[test]
fn repo_fetch_discovers_the_base_from_native_init_identity() {
    let scope = TempDir::new("cli-fetch-after-init-origin").expect("origin scope");
    let (origin, seed, branch) = seed_bare_origin(scope.path(), "dotfiles");
    let home = TempDir::new("cli-fetch-after-init-home").expect("home");
    let state = TempDir::new("cli-fetch-after-init-state").expect("state");
    let url = format!("file://{}", origin.display());

    let initialized = init_bin(&home, &state)
        .args(["init", "--yes", "--branch", &branch, &url])
        .env("DOT_INIT_SKIP_PROVIDER", "1")
        .env("DOT_BASH", "/definitely/missing/fallback")
        .output()
        .expect("native init");
    assert_eq!(
        initialized.status.code(),
        Some(0),
        "native init failed: {}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    assert!(state.path().join("dot/init/completed").is_file());

    seed_advance(&seed, "tracked.txt", b"origin-two\n");
    let expected = repos_git_line(&seed, &["rev-parse", "HEAD"]);
    let before = repos_prefix_line(
        &home.path().join(".dotfiles"),
        home.path(),
        &["rev-parse", &format!("refs/remotes/origin/{branch}")],
    );
    assert_ne!(before, expected, "fixture remote advanced");

    let fetched = init_bin(&home, &state)
        .arg("fetch")
        .output()
        .expect("native repository fetch");
    assert_eq!(
        fetched.status.code(),
        Some(0),
        "fetch failed: {}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    assert_eq!(fetched.stdout, b"==> Fetching dotfiles...\n");
    assert_eq!(
        repos_prefix_line(
            &home.path().join(".dotfiles"),
            home.path(),
            &["rev-parse", &format!("refs/remotes/origin/{branch}")],
        ),
        expected
    );
    let fetch_head = home.path().join(".dotfiles/FETCH_HEAD");
    assert_eq!(
        std::fs::metadata(&fetch_head)
            .expect("FETCH_HEAD metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        std::fs::read(&fetch_head)
            .expect("FETCH_HEAD bytes")
            .starts_with(expected.as_bytes()),
        "FETCH_HEAD records the fetched generation"
    );
}

#[cfg(unix)]
#[test]
fn binary_init_reloads_the_configuration_it_just_cloned() {
    let scope = TempDir::new("cli-init-reload-origin").expect("origin scope");
    let (origin, seed, branch) = seed_bare_origin(scope.path(), "dotfiles");
    std::fs::create_dir_all(seed.join(".config/dot")).expect("config parent");
    seed_advance(
        &seed,
        ".config/dot/config",
        b"version=1\ndependency_provider=shdeps\n",
    );
    let home = TempDir::new("cli-init-reload-home").expect("home");
    let state = TempDir::new("cli-init-reload-state").expect("state");
    let url = format!("file://{}", origin.display());
    let (path, poison_record) = poison_curl(scope.path());

    let output = init_bin(&home, &state)
        .args(["init", "--yes", "--branch", &branch, &url])
        .env("DOT_BASH", dot_test_support::bash())
        .env("PATH", path)
        .output()
        .expect("run native init with cloned config");

    assert_eq!(output.status.code(), Some(1));
    assert!(
        poison_record.is_file(),
        "convergence retained the pre-clone provider=none configuration"
    );
    assert!(state.path().join("dot/init/transaction").is_dir());
    assert!(!state.path().join("dot/init/completed").exists());
}

/// An initialized client (provider `none`) whose origin's next base commits
/// write `files` (the client config among them), so the following `dot
/// update` meets that config first at its post-base-pull reload. Returns
/// the origin scope (held for the test), home, and state.
#[cfg(unix)]
fn client_pulling(label: &str, files: &[(&str, &[u8])]) -> (TempDir, TempDir, TempDir) {
    let scope = TempDir::new(&format!("{label}-origin")).expect("origin scope");
    let (origin, seed, branch) = seed_bare_origin(scope.path(), "dotfiles");
    std::fs::create_dir_all(seed.join(".config/dot")).expect("config parent");
    seed_advance(&seed, ".config/dot/config", b"version=1\n");
    let home = TempDir::new(&format!("{label}-home")).expect("home");
    let state = TempDir::new(&format!("{label}-state")).expect("state");
    let url = format!("file://{}", origin.display());
    let initialized = init_bin(&home, &state)
        .args(["init", "--yes", "--branch", &branch, &url])
        .output()
        .expect("native init");
    assert_eq!(
        initialized.status.code(),
        Some(0),
        "native init failed: {}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    for (file, body) in files {
        if let Some(parent) = Path::new(file).parent() {
            std::fs::create_dir_all(seed.join(parent)).expect("seed parent");
        }
        seed_advance(&seed, file, body);
    }
    (scope, home, state)
}

/// A `dot init` whose convergence failed after its checkout committed.
#[cfg(unix)]
struct UnfinishedInit {
    _scope: TempDir,
    /// Seed clone of the origin, to fix it.
    seed: PathBuf,
    home: TempDir,
    state: TempDir,
    branch: String,
    url: String,
    /// The failed `dot init` run.
    init: std::process::Output,
}

/// The overlay descriptor that fails [`unfinished_init`]'s convergence.
#[cfg(unix)]
const UNFINISHED_INIT_OVERLAY: &str = ".config/dot/overlays.d/10-missing.conf";

/// Run a `dot init` whose convergence fails: the origin's first commits
/// carry an overlay descriptor whose repository does not exist, so the
/// update the init runs fails after the checkout committed.
#[cfg(unix)]
fn unfinished_init(label: &str) -> UnfinishedInit {
    let scope = TempDir::new(&format!("{label}-origin")).expect("origin scope");
    let (origin, seed, branch) = seed_bare_origin(scope.path(), "dotfiles");
    std::fs::create_dir_all(seed.join(".config/dot/overlays.d")).expect("config parent");
    seed_advance(&seed, ".config/dot/config", b"version=1\n");
    seed_advance(
        &seed,
        UNFINISHED_INIT_OVERLAY,
        b"url=file:///nonexistent/dot-test-missing-overlay.git\n",
    );
    let home = TempDir::new(&format!("{label}-home")).expect("home");
    let state = TempDir::new(&format!("{label}-state")).expect("state");
    let url = format!("file://{}", origin.display());
    let init = init_bin(&home, &state)
        .args(["init", "--yes", "--branch", &branch, &url])
        .output()
        .expect("native init");
    assert_eq!(
        init.status.code(),
        Some(1),
        "the overlay should fail init's convergence: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    UnfinishedInit {
        _scope: scope,
        seed,
        home,
        state,
        branch,
        url,
        init,
    }
}

/// The phase the initialization transaction under `state` records, if any.
#[cfg(unix)]
fn transaction_phase(state: &TempDir) -> Option<String> {
    let record = std::fs::read_to_string(state.path().join("dot/init/transaction/record")).ok()?;
    record
        .lines()
        .find_map(|line| line.strip_prefix("phase="))
        .map(str::to_string)
}

#[cfg(unix)]
#[test]
fn binary_init_names_the_unfinished_initialization_when_convergence_fails() {
    let unfinished = unfinished_init("cli-init-unfinished-notice");
    let stderr = String::from_utf8_lossy(&unfinished.init.stderr);
    // The last line, after the update's own diagnostics.
    assert!(
        stderr.ends_with(&format!(
            "dot init: initialization is incomplete (stopped at phase converging); \
             rerun 'dot init --branch {} {}' to finish it\n",
            unfinished.branch, unfinished.url
        )),
        "{stderr}"
    );
    assert_eq!(
        transaction_phase(&unfinished.state).as_deref(),
        Some("converging")
    );
}

#[cfg(unix)]
#[test]
fn a_resumed_init_names_the_failed_update_and_not_an_unsafe_resume() {
    let unfinished = unfinished_init("cli-init-resumed-notice");
    let (home, state) = (&unfinished.home, &unfinished.state);
    let rerun = || {
        init_bin(home, state)
            .args(["init", "--branch", &unfinished.branch, &unfinished.url])
            .output()
            .expect("rerun dot init")
    };
    // The update fails again for the same reason: the same last line as the
    // first run's. The update itself names the reason on standard output.
    let again = rerun();
    assert_eq!(again.status.code(), Some(1));
    let (first, second) = (
        String::from_utf8_lossy(&unfinished.init.stderr).into_owned(),
        String::from_utf8_lossy(&again.stderr).into_owned(),
    );
    assert_eq!(second.lines().last(), first.lines().last());
    let shown = String::from_utf8_lossy(&again.stdout);
    assert!(shown.contains("missing"), "no reason: {shown}{second}");
    assert!(!second.contains("could not be resumed safely"), "{second}");
    assert_eq!(transaction_phase(state).as_deref(), Some("converging"));

    // A client that is not the recorded one is what the old line is for.
    let git_dir = home.path().join(".dotfiles");
    std::fs::rename(&git_dir, home.path().join("moved")).expect("move the client away");
    let changed = rerun();
    assert_eq!(changed.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&changed.stderr),
        "dot init: initialization transaction could not be resumed safely\n"
    );
}

#[cfg(unix)]
#[test]
fn doctor_warns_about_an_unfinished_init() {
    let unfinished = unfinished_init("cli-doctor-unfinished");
    let output = init_bin(&unfinished.home, &unfinished.state)
        .arg("doctor")
        .output()
        .expect("dot doctor");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected = format!(
        "  ⚠ dot init did not finish\n    \
         {}/dot/init/transaction stopped at phase converging\n    \
         → run 'dot update' or rerun 'dot init --branch {} {}' to finish it\n",
        unfinished.state.path().display(),
        unfinished.branch,
        unfinished.url
    );
    assert!(stdout.contains(&expected), "{stdout}");
}

#[cfg(unix)]
#[test]
fn a_clean_update_finishes_an_unfinished_init() {
    let unfinished = unfinished_init("cli-update-finishes-init");
    let (home, state) = (&unfinished.home, &unfinished.state);
    std::fs::remove_file(unfinished.seed.join(UNFINISHED_INIT_OVERLAY))
        .expect("drop the bad overlay");
    seed_advance(
        &unfinished.seed,
        ".config/dot/config",
        b"version=1\n# fixed\n",
    );
    let output = init_bin(home, state)
        .args(["update", "--quiet"])
        .output()
        .expect("dot update");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!state.path().join("dot/init/transaction").exists());
    let completed =
        std::fs::read_to_string(state.path().join("dot/init/completed")).expect("completed");
    assert!(completed.contains("\nphase=complete\n"), "{completed}");
    let doctor = init_bin(home, state)
        .arg("doctor")
        .output()
        .expect("dot doctor");
    let stdout = String::from_utf8_lossy(&doctor.stdout);
    assert!(!stdout.contains("dot init did not finish"), "{stdout}");
    let status = init_bin(home, state)
        .args(["init", "--status"])
        .output()
        .expect("dot init --status");
    assert!(
        String::from_utf8_lossy(&status.stdout).starts_with("initialization: complete\n"),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[cfg(unix)]
#[test]
fn a_failed_update_leaves_an_unfinished_init() {
    let unfinished = unfinished_init("cli-update-keeps-init");
    let output = init_bin(&unfinished.home, &unfinished.state)
        .args(["update", "--quiet"])
        .output()
        .expect("dot update");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        transaction_phase(&unfinished.state).as_deref(),
        Some("converging")
    );
    assert!(!unfinished.state.path().join("dot/init/completed").exists());
}

/// One `dot update --cron` run: exit code, stderr, and the last
/// `update.log` line without its epoch.
#[cfg(unix)]
fn cron_update(home: &TempDir, state: &TempDir) -> (Option<i32>, String, String) {
    let output = init_bin(home, state)
        .args(["update", "--cron"])
        .output()
        .expect("cron update");
    let log = std::fs::read_to_string(state.path().join("dot/update.log")).unwrap_or_default();
    let last = log
        .lines()
        .last()
        .and_then(|line| line.split_once(' '))
        .map(|(_, outcome)| outcome.to_string())
        .unwrap_or_default();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        last,
    )
}

#[cfg(unix)]
#[test]
fn a_cron_update_pulls_a_new_version_of_a_touched_file() {
    // The new time alone made the file look edited, and since its content is
    // not that of the new commit either, every cron run skipped from then on.
    let (scope, home, state) = client_pulling("cli-cron-touched", &[("tracked", b"one\n")]);
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{stderr}");

    let tracked = home.path().join("tracked");
    std::fs::File::options()
        .write(true)
        .open(&tracked)
        .and_then(|file| file.set_modified(std::time::UNIX_EPOCH))
        .expect("touch the file");
    seed_advance(&scope.path().join("dotfiles-seed"), "tracked", b"two\n");
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&tracked).expect("tracked"), "two\n");
}

#[cfg(unix)]
#[test]
fn an_update_that_cannot_read_its_upstream_is_degraded_and_says_so() {
    // It counted as "no upstream", a choice, so a host that got no updates any
    // more recorded a success each time.
    let (_scope, home, state) = client_pulling("cli-lost-upstream", &[("new", b"new\n")]);
    let git_dir = home.path().join(".dotfiles");
    let git = |args: &[&str]| {
        let output = dot_test_support::git()
            .arg("--git-dir")
            .arg(&git_dir)
            .args(args)
            .output()
            .expect("client git");
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout)
            .expect("UTF-8")
            .trim()
            .to_string()
    };
    let branch = git(&["symbolic-ref", "--short", "HEAD"]);
    git(&["update-ref", "-d", &format!("refs/remotes/origin/{branch}")]);

    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(
        (code, outcome.as_str()),
        (Some(1), "degraded update repos:dotfiles"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "  warning: dotfiles checkout gets no updates: its upstream origin/{branch} is gone here; run 'git --git-dir="
        )),
        "{stderr}"
    );
    let record =
        std::fs::read_to_string(state.path().join("dot/update.last-failure")).expect("record");
    assert!(
        record.contains("\trepos\tdotfiles\tupstream cannot be read\n"),
        "{record}"
    );
    // Cron mails what is printed, so it says that once a day, but stays
    // degraded.
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(
        (code, stderr.as_str(), outcome.as_str()),
        (Some(1), "", "degraded update repos:dotfiles")
    );

    // What the warning says to do helps.
    git(&["fetch", "-q"]);
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{stderr}");
    assert!(home.path().join("new").exists());

    // Another cause is news again, although HEAD has not moved.
    git(&["config", "--unset", &format!("branch.{branch}.remote")]);
    let (code, stderr, _) = cron_update(&home, &state);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "gets no updates: Git cannot follow its upstream setting; set another: 'git "
        ),
        "{stderr}"
    );

    // Without a configured upstream there is nothing to follow, and no fault.
    git(&["config", "--unset", &format!("branch.{branch}.merge")]);
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(
        (code, stderr.as_str(), outcome.as_str()),
        (Some(0), "", "ok update")
    );
}

#[cfg(unix)]
#[test]
fn an_overlay_without_a_readable_upstream_does_not_keep_init_from_finishing() {
    let scope = TempDir::new("cli-init-lost-origin").expect("origin scope");
    let (overlay, _, overlay_branch) = seed_bare_origin(scope.path(), "work");
    let (origin, seed, branch) = seed_bare_origin(scope.path(), "dotfiles");
    std::fs::create_dir_all(seed.join(".config/dot/overlays.d")).expect("config parent");
    seed_advance(&seed, ".config/dot/config", b"version=1\n");
    let url = format!("file://{}", overlay.display());
    seed_advance(
        &seed,
        ".config/dot/overlays.d/10-work.conf",
        format!("url={url}\n").as_bytes(),
    );
    let home = TempDir::new("cli-init-lost-home").expect("home");
    let state = TempDir::new("cli-init-lost-state").expect("state");
    let checkout = home.path().join(".dotfiles-work");
    let copy = format!("refs/remotes/origin/{overlay_branch}");
    repos_git(
        home.path(),
        &["clone", "-q", &url, checkout.to_str().expect("UTF-8")],
    );
    repos_git(&checkout, &["update-ref", "-d", &copy]);

    let url = format!("file://{}", origin.display());
    let init = init_bin(&home, &state)
        .args(["init", "--yes", "--branch", &branch, &url])
        .output()
        .expect("native init");
    let said = String::from_utf8_lossy(&init.stdout) + String::from_utf8_lossy(&init.stderr);
    assert_eq!(init.status.code(), Some(0), "{said}");
    assert!(said.contains("work overlay gets no updates: "), "{said}");

    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(
        (code, outcome.as_str()),
        (Some(1), "degraded update repos:work"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn an_edit_that_blocks_an_overlay_is_kept_and_named_until_it_is_gone() {
    // Cron looks only at the base for edits. The overlay's pull left conflict
    // markers in the live file, and every later run failed.
    let scope = TempDir::new("cli-overlay-edit-origin").expect("origin scope");
    let (overlay, overlay_seed, _) = seed_bare_origin(scope.path(), "work");
    std::fs::create_dir_all(overlay_seed.join("home")).expect("overlay home");
    seed_advance(&overlay_seed, "home/f", b"head\n");
    let conf = format!("url=file://{}\n", overlay.display());
    let (base, home, state) = client_pulling(
        "cli-overlay-edit",
        &[(".config/dot/overlays.d/10-work.conf", conf.as_bytes())],
    );
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{stderr}");
    let live = home.path().join("f");
    let read = || std::fs::read_to_string(&live).expect("live file");
    assert_eq!(read(), "head\n");

    write(&live, "mine\n");
    seed_advance(&overlay_seed, "home/f", b"news\n");
    // The rest of the client still arrives.
    seed_advance(&base.path().join("dotfiles-seed"), "later", b"later\n");
    let blocked = || {
        let run = init_bin(&home, &state)
            .args(["update", "--cron"])
            .output()
            .expect("cron update");
        assert_eq!(run.status.code(), Some(1));
        assert_eq!(read(), "mine\n");
        let log = std::fs::read_to_string(state.path().join("dot/update.log")).expect("log");
        assert!(log.ends_with(" degraded update repos:work\n"), "{log}");
        [run.stdout, run.stderr]
            .map(|said| String::from_utf8(said).expect("UTF-8"))
            .concat()
    };
    let said = blocked();
    assert!(
        said.contains("warning: work overlay is not updated, because the update changes files with local edits: home/f; "),
        "{said}"
    );
    assert!(home.path().join("later").exists());
    let record =
        std::fs::read_to_string(state.path().join("dot/update.last-failure")).expect("record");
    assert!(
        record.contains("\trepos\twork\tlocal edits block the pull: home/f\n"),
        "{record}"
    );
    // Cron mails what is printed, so it says that once a day.
    assert_eq!(blocked(), "");

    write(&live, "head\n");
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{stderr}");
    assert_eq!(read(), "news\n");
}

#[cfg(unix)]
#[test]
fn a_cron_update_finishes_what_an_ended_one_was_writing() {
    // A base with half of the new files said `skip dirty` from then on. An
    // overlay, optional or not, said `ok` and got no more updates.
    for (path, optional) in [
        (None, ""),
        (Some("work"), ""),
        (Some("work"), "optional=true\n"),
    ] {
        let scope = TempDir::new("cli-ended-origin").expect("origin scope");
        let (overlay, overlay_seed, _) = seed_bare_origin(scope.path(), "work");
        std::fs::create_dir_all(overlay_seed.join("home")).expect("overlay home");
        for file in ["a", "b", "c"] {
            seed_advance(&overlay_seed, &format!("home/{file}"), b"old\n");
        }
        let conf = format!("url=file://{}\n{optional}", overlay.display());
        let (base, home, state) = client_pulling(
            "cli-ended",
            &[
                ("share/a", b"old\n"),
                ("share/b", b"old\n"),
                ("share/c", b"old\n"),
                (".config/dot/overlays.d/10-work.conf", conf.as_bytes()),
            ],
        );
        let (code, stderr, outcome) = cron_update(&home, &state);
        assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{stderr}");
        let (seed, git_dir, root, folder) = match path {
            None => (
                base.path().join("dotfiles-seed"),
                home.path().join(".dotfiles"),
                home.path().to_path_buf(),
                "share",
            ),
            Some(_) => (
                overlay_seed,
                home.path().join(".dotfiles-work/.git"),
                home.path().join(".dotfiles-work"),
                "home",
            ),
        };
        for file in ["a", "b", "c"] {
            seed_advance(&seed, &format!("{folder}/{file}"), b"new\n");
        }

        // Git is ended by the filter of `b`, and dot by the test.
        write(
            &git_dir.join("info/attributes"),
            &format!("{folder}/b filter=stop\n"),
        );
        let git = |args: &[&str]| {
            fixture_git()
                .arg("--git-dir")
                .arg(&git_dir)
                .arg("--work-tree")
                .arg(&root)
                .args(args)
                .current_dir(&root)
                .output()
                .expect("git")
        };
        let text = |args: &[&str]| {
            let output = git(args);
            String::from_utf8(output.stdout)
                .expect("UTF-8")
                .trim()
                .to_string()
        };
        git(&["fetch", "-q"]);
        let (head, onto) = (text(&["rev-parse", "HEAD"]), text(&["rev-parse", "@{u}"]));
        write(
            &git_dir.join("dot-rebase-inflight"),
            &format!("{head} {onto}\n"),
        );
        let filter = "filter.stop.smudge=kill -TERM $PPID; cat";
        assert_eq!(git(&["-c", filter, "rebase", &onto]).status.code(), None);
        std::fs::remove_file(git_dir.join("info/attributes")).expect("attributes");
        let _ = std::fs::remove_file(root.join(folder).join("b"));

        // Git that was killed, or a power loss, leaves its lock too. Nobody but
        // the user can tell whether another Git holds it, so the run stops.
        let lock = git_dir.join("index.lock");
        write(&lock, "");
        let cron = || {
            let run = init_bin(&home, &state)
                .args(["update", "--cron"])
                .output()
                .expect("cron update");
            let log = std::fs::read_to_string(state.path().join("dot/update.log")).expect("log");
            assert!(!log.ends_with(" ok update\n"), "{log}");
            String::from_utf8_lossy(&[run.stdout, run.stderr].concat()).into_owned()
        };
        let said = cron();
        let step = format!("delete {} if no Git command runs there", lock.display());
        assert!(said.contains(&step), "{step}: {said}");
        assert!(said.contains(" rebase --abort"), "{said}");
        if path.is_some() {
            assert_eq!(cron(), "", "an overlay is named once a day");
        }
        assert_eq!(text(&["rev-parse", "HEAD"]), head);
        std::fs::remove_file(&lock).expect("unlock");

        let (code, stderr, outcome) = cron_update(&home, &state);
        assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{stderr}");
        // Cron hides the row of an overlay, and nothing is left to do.
        let said = stderr.contains("an update was ended while it wrote files");
        assert_eq!(said, path.is_none(), "{stderr}");
        assert_eq!(text(&["rev-parse", "HEAD"]), onto);
        for file in ["a", "b", "c"] {
            let live = root.join(folder).join(file);
            assert_eq!(std::fs::read(live).expect("live"), b"new\n");
        }
        let (code, stderr, outcome) = cron_update(&home, &state);
        assert_eq!((code, outcome.as_str()), (Some(0), "ok update"));
        assert_eq!(stderr, "");
    }
}

#[cfg(unix)]
#[test]
fn an_installed_optional_overlay_that_cannot_be_pulled_is_named() {
    // Nothing told that it got no more updates: not the run, not its record.
    let scope = TempDir::new("cli-optional-stuck-origin").expect("origin scope");
    let (overlay, overlay_seed, _) = seed_bare_origin(scope.path(), "work");
    std::fs::create_dir_all(overlay_seed.join("home")).expect("overlay home");
    seed_advance(&overlay_seed, "home/f", b"one\n");
    let conf = format!("url=file://{}\noptional=true\n", overlay.display());
    let (base, home, state) = client_pulling(
        "cli-optional-stuck",
        &[(".config/dot/overlays.d/10-work.conf", conf.as_bytes())],
    );
    // All that a run prints: an overlay's warning goes to stdout.
    let cron = || {
        let run = init_bin(&home, &state)
            .args(["update", "--cron"])
            .output()
            .expect("cron update");
        let log = std::fs::read_to_string(state.path().join("dot/update.log")).expect("log");
        let outcome = log.lines().last().and_then(|line| line.split_once(' '));
        (
            run.status.code(),
            String::from_utf8_lossy(&[run.stdout, run.stderr].concat()).into_owned(),
            outcome.expect("outcome").1.to_string(),
        )
    };
    let (code, said, outcome) = cron();
    assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{said}");
    let live = home.path().join("f");
    let read = || std::fs::read_to_string(&live).expect("live file");
    let base_seed = base.path().join("dotfiles-seed");

    // A lock that a killed Git left.
    let lock = home.path().join(".dotfiles-work/.git/index.lock");
    write(&lock, "");
    seed_advance(&overlay_seed, "home/f", b"two\n");
    seed_advance(&base_seed, "later", b"later\n");
    let (code, said, outcome) = cron();
    assert_eq!(code, Some(1), "{said}");
    assert!(
        outcome.starts_with("degraded update repos:work (") && outcome.contains("index.lock"),
        "{outcome}"
    );
    // Cron mails what is printed: not before it has lasted, and then once a day.
    assert_eq!(said, "");
    let marker = home.path().join(".dotfiles-work/.git/dot-stuck");
    let make_older = || {
        let text = std::fs::read_to_string(&marker).expect("marker");
        let mut numbers = text.split_whitespace().map(|word| word.parse::<i64>());
        let (first, last) = (numbers.next(), numbers.next());
        let (first, last) = (first.expect("first"), last.expect("last"));
        let first = first.expect("number") - 7200;
        write(&marker, &format!("{first} {} -1\n", last.expect("number")));
    };
    make_older();
    let (_, said, _) = cron();
    assert_eq!(said.lines().count(), 1, "{said}");
    assert!(
        said.contains("warning: work overlay is not updated: ") && said.contains("index.lock"),
        "{said}"
    );
    let (code, said, _) = cron();
    assert_eq!((code, said.as_str()), (Some(1), ""));
    assert_eq!(read(), "one\n");
    assert!(home.path().join("later").exists(), "the rest still arrives");
    let by_hand = init_bin(&home, &state)
        .arg("update")
        .output()
        .expect("update");
    assert_eq!(by_hand.status.code(), Some(1));
    let said = String::from_utf8_lossy(&[by_hand.stdout, by_hand.stderr].concat()).into_owned();
    assert!(said.contains("work overlay is not updated: "), "{said}");
    std::fs::remove_file(&lock).expect("unlock");

    // A commit of the user's that conflicts: tried once, then named every time.
    let checkout = home.path().join(".dotfiles-work");
    write(&checkout.join("home/f"), "mine\n");
    let identity = ["-c", "user.name=t", "-c", "user.email=t@t"];
    repos_git(
        &checkout,
        &[&identity[..], &["commit", "-qam", "mine"]].concat(),
    );
    for run in ["the conflict", "the frozen rebase"] {
        make_older();
        let (code, said, outcome) = cron();
        assert_eq!(code, Some(1), "{run}: {said}");
        assert!(
            outcome.starts_with("degraded update repos:work ("),
            "{run}: {outcome}"
        );
        assert!(
            said.contains("work overlay is not updated: "),
            "{run}: {said}"
        );
    }
    repos_git(&checkout, &["reset", "-q", "--hard", "@{upstream}"]);
    let (code, said, outcome) = cron();
    assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{said}");
    assert_eq!(read(), "two\n");
    assert!(!marker.exists(), "a good run ends the row of failed ones");

    // A new commit that no update may bring.
    let reserved = overlay_seed.join("home/.dotfiles");
    std::fs::create_dir_all(&reserved).expect("reserved folder");
    seed_advance(&overlay_seed, "home/.dotfiles/evil", b"bad\n");
    let (code, said, outcome) = cron();
    assert_eq!(code, Some(1), "{said}");
    assert_eq!(
        outcome,
        "degraded update repos:work (the new commit failed validation)"
    );
    repos_git(&overlay_seed, &["reset", "-q", "--hard", "HEAD~1"]);
    repos_git(&overlay_seed, &["push", "-q", "-f", "origin", "HEAD"]);
    let (code, said, outcome) = cron();
    assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{said}");
    assert!(!marker.exists());

    // A remote that does not answer is recorded, but makes no mail.
    let from = format!("file://{}", overlay.display());
    let dead = "url.http://127.0.0.1:1/.insteadOf";
    repos_git(&checkout, &["config", dead, &from]);
    let (code, said, outcome) = cron();
    assert_eq!((code, said.as_str()), (Some(1), ""), "{outcome}");
    make_older();
    let (code, said, outcome) = cron();
    assert_eq!((code, said.as_str()), (Some(1), ""), "{outcome}");
    assert!(
        outcome.starts_with("degraded update repos:work (the remote can't be reached: "),
        "{outcome}"
    );
    repos_git(&checkout, &["config", "--unset", dead]);
    let (code, said, outcome) = cron();
    assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{said}");
}

/// A client whose base tracks `f` and whose overlay ships it too, so that it is
/// a link into the overlay.
#[cfg(unix)]
struct SharedFile {
    scope: TempDir,
    _overlay: TempDir,
    home: TempDir,
    state: TempDir,
}

#[cfg(unix)]
impl SharedFile {
    fn new(label: &str) -> Self {
        let overlay_scope = TempDir::new(&format!("{label}-overlay")).expect("overlay scope");
        let (overlay, seed, _) = seed_bare_origin(overlay_scope.path(), "work");
        std::fs::create_dir_all(seed.join("home")).expect("overlay home");
        seed_advance(&seed, "home/f", b"overlay\n");
        let conf = format!("url=file://{}\n", overlay.display());
        let (scope, home, state) = client_pulling(
            label,
            &[
                ("f", b"base\n"),
                ("g", b"base\n"),
                (".config/dot/overlays.d/10-work.conf", conf.as_bytes()),
            ],
        );
        let client = Self {
            scope,
            _overlay: overlay_scope,
            home,
            state,
        };
        client.update("the first update", Some(0));
        client.assert_linked("the first update");
        client
    }

    fn seed(&self) -> PathBuf {
        self.scope.path().join("dotfiles-seed")
    }

    fn git(&self, args: &[&str]) -> String {
        let done = dot_test_support::git()
            .arg("--git-dir")
            .arg(self.home.path().join(".dotfiles"))
            .arg("--work-tree")
            .arg(self.home.path())
            .current_dir(self.home.path())
            .args(args)
            .output()
            .expect("client git");
        assert!(done.status.success(), "git {args:?}");
        String::from_utf8(done.stdout).expect("UTF-8")
    }

    fn update(&self, label: &str, expected: Option<i32>) {
        let (code, stderr, outcome) = cron_update(&self.home, &self.state);
        assert_eq!(code, expected, "{label}: {outcome}: {stderr}");
    }

    /// `f` is Dot's link, and Git sees nothing to complain about.
    fn assert_linked(&self, label: &str) {
        let live = self.home.path().join("f");
        let target = std::fs::read_link(&live).expect(label);
        assert_eq!(target, Path::new(".dotfiles-work/home/f"), "{label}");
        assert_eq!(self.git(&["status", "--porcelain", "-uno"]), "", "{label}");
    }
}

#[cfg(unix)]
#[test]
fn a_base_file_that_an_overlay_replaces_does_not_block_the_base() {
    // Git does not update a file that it was told to skip. It refused the whole
    // pull, so the client got nothing any more.
    type News = fn(&Path);
    let cases: [(&str, News); 4] = [
        ("new content", |seed| seed_advance(seed, "f", b"news\n")),
        ("made executable", |seed| {
            make_executable(&seed.join("f"));
            seed_advance(seed, "f", b"base\n");
        }),
        ("removed", |seed| {
            std::fs::remove_file(seed.join("f")).expect("remove");
            seed_advance(seed, "h", b"news\n");
        }),
        ("another file", |seed| seed_advance(seed, "g", b"news\n")),
    ];
    for (label, news) in cases {
        let client = SharedFile::new("cli-shared");
        news(&client.seed());
        client.update(label, Some(0));
        client.assert_linked(label);
        let behind = client.git(&["rev-list", "--count", "HEAD..@{upstream}"]);
        assert_eq!(behind.trim(), "0", "{label}");
        client.update(label, Some(0));
        client.assert_linked(label);
    }
}

#[cfg(unix)]
#[test]
fn an_update_from_a_directory_below_the_home_does_the_same() {
    // Git takes the names of files relative to the current directory.
    let client = SharedFile::new("cli-shared-below");
    let below = client.home.path().join("d");
    std::fs::create_dir(&below).expect("directory");
    seed_advance(&client.seed(), "f", b"news\n");
    std::fs::create_dir(client.seed().join("d")).expect("seed directory");
    // The name that `f` would be from there.
    seed_advance(&client.seed(), "d/f", b"mine\n");
    for label in ["with news", "without"] {
        let run = init_bin(&client.home, &client.state)
            .arg("update")
            .current_dir(&below)
            .output()
            .expect("update");
        let said = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(0), "{label}: {said}");
        client.assert_linked(label);
    }
    // An edit there is still one.
    write(&below.join("f"), "edited\n");
    assert_eq!(client.git(&["status", "--porcelain", "-uno"]), " M d/f\n");
}

#[cfg(unix)]
#[test]
fn a_failed_pull_leaves_the_links_on_base_files() {
    let client = SharedFile::new("cli-shared-conflict");
    write(&client.home.path().join("g"), "mine\n");
    client.git(&["config", "user.name", "T"]);
    client.git(&["config", "user.email", "t@e"]);
    client.git(&["commit", "-qam", "mine"]);
    seed_advance(&client.seed(), "g", b"theirs\n");
    seed_advance(&client.seed(), "f", b"news\n");
    client.update("a conflict", Some(1));
    client.assert_linked("a conflict");
}

#[cfg(unix)]
#[test]
fn a_link_of_the_user_on_a_base_file_is_left_alone() {
    let client = SharedFile::new("cli-shared-own");
    let live = client.home.path().join("f");
    std::fs::remove_file(&live).expect("remove Dot's link");
    std::os::unix::fs::symlink("elsewhere", &live).expect("own link");
    seed_advance(&client.seed(), "f", b"news\n");
    client.update("own link", Some(1));
    let target = std::fs::read_link(&live).expect("own link");
    assert_eq!(target, Path::new("elsewhere"));
}

#[cfg(unix)]
#[test]
fn an_update_sets_a_link_again_that_a_killed_one_took_away() {
    let client = SharedFile::new("cli-shared-killed");
    // The link is still there, but looks like an edit.
    client.git(&["update-index", "--no-skip-worktree", "f"]);
    assert_ne!(client.git(&["status", "--porcelain", "-uno"]), "");
    client.update("killed early", Some(0));
    client.assert_linked("killed early");
    let log = std::fs::read_to_string(client.state.path().join("dot/update.log")).expect("log");
    assert!(log.ends_with(" ok update\n"), "{log}");

    client.git(&["update-index", "--no-skip-worktree", "f"]);
    client.git(&["checkout", "--", "f"]);
    let live = client.home.path().join("f");
    assert!(std::fs::read_link(&live).is_err(), "the base file is there");
    client.update("killed late", Some(0));
    client.assert_linked("killed late");
}

#[cfg(unix)]
#[test]
fn a_bare_client_that_fetches_no_copies_learns_how_to() {
    let (_scope, home, state) = client_pulling("cli-bare-upstream", &[("new", b"new\n")]);
    let git_dir = home.path().join(".dotfiles");
    // As `git clone --bare` leaves it.
    let unset = dot_test_support::git()
        .arg("--git-dir")
        .arg(&git_dir)
        .args(["config", "--unset-all", "remote.origin.fetch"])
        .status()
        .expect("client git");
    assert!(unset.success());
    let (code, stderr, _) = cron_update(&home, &state);
    assert_eq!(code, Some(1), "{stderr}");
    let steps: Vec<&str> = stderr
        .split('\'')
        .filter(|part| part.starts_with("git "))
        .collect();
    assert_eq!(steps.len(), 2, "{stderr}");
    for step in steps {
        let done = Command::new("sh")
            .args(["-c", step])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("run the step");
        assert!(done.success(), "{step}");
    }
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!((code, outcome.as_str()), (Some(0), "ok update"), "{stderr}");
    assert!(home.path().join("new").exists());
}

/// What a user did to the tracked file `f` of a client: its path, and a `git`
/// that runs in the client.
#[cfg(unix)]
type Edit = fn(&Path, &dyn Fn(&[&str]));

/// Cron updates of a client in which `f` is `head`, with `edit` made, and with
/// `news` as the upstream's next version, if any: the outcome, and `f` before
/// and after as mode, link target or content.
#[cfg(unix)]
fn cron_with_edit(news: Option<&[u8]>, edit: Edit) -> (String, String, String) {
    use std::os::unix::fs::PermissionsExt as _;

    let (scope, home, state) = client_pulling("cli-cron-edit", &[("f", b"head\n")]);
    let (code, stderr, _) = cron_update(&home, &state);
    assert_eq!(code, Some(0), "{stderr}");
    let file = home.path().join("f");
    let git = |args: &[&str]| {
        let done = dot_test_support::git()
            .arg("--git-dir")
            .arg(home.path().join(".dotfiles"))
            .arg("--work-tree")
            .arg(home.path())
            .current_dir(home.path())
            .args(args)
            .status()
            .expect("client git");
        assert!(done.success(), "git {args:?}");
    };
    let look = || {
        if let Ok(target) = std::fs::read_link(&file) {
            return format!("-> {}", target.display());
        }
        let executable = file.metadata().expect("f").permissions().mode() & 0o100 != 0;
        let content = std::fs::read_to_string(&file).expect("f");
        format!("{}{}", if executable { "x " } else { "" }, content.trim())
    };
    edit(&file, &git);
    if let Some(news) = news {
        seed_advance(&scope.path().join("dotfiles-seed"), "f", news);
    }
    let before = look();
    let (_, _, outcome) = cron_update(&home, &state);
    (outcome, before, look())
}

#[cfg(unix)]
fn write(path: &Path, content: &str) {
    std::fs::write(path, content).expect("edit");
}

#[cfg(unix)]
fn commit_all(git: &dyn Fn(&[&str])) {
    // In the client's own config: an update that rebases the commit needs it too.
    git(&["config", "user.name", "T"]);
    git(&["config", "user.email", "t@e"]);
    git(&["commit", "-qam", "mine"]);
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("edit");
}

#[cfg(unix)]
#[test]
fn a_cron_update_never_overwrites_an_edit() {
    // The content of each is that of the upstream, so cron took it for its own.
    let cases: [(&str, Option<&[u8]>, Edit); 7] = [
        ("staged, then put back", None, |f, git| {
            write(f, "staged\n");
            git(&["add", "f"]);
            write(f, "head\n");
        }),
        (
            "staged, then the new version by hand",
            Some(b"new\n"),
            |f, git| {
                write(f, "staged\n");
                git(&["add", "f"]);
                write(f, "new\n");
            },
        ),
        ("committed, then put back", None, |f, git| {
            write(f, "mine\n");
            commit_all(git);
            write(f, "head\n");
        }),
        ("removed from the index only", Some(b"new\n"), |f, git| {
            write(f, "new\n");
            git(&["rm", "-q", "--cached", "f"]);
        }),
        ("made executable", None, |f, _| make_executable(f)),
        (
            "the new version, made executable",
            Some(b"new\n"),
            |f, _| {
                write(f, "new\n");
                make_executable(f);
            },
        ),
        ("a link to the new version", Some(b"new\n"), |f, _| {
            write(&f.with_file_name("elsewhere"), "new\n");
            std::fs::remove_file(f).expect("edit");
            std::os::unix::fs::symlink("elsewhere", f).expect("edit");
        }),
    ];
    for (label, news, edit) in cases {
        let (outcome, before, after) = cron_with_edit(news, edit);
        assert_eq!(after, before, "{label}: {outcome}");
        assert_eq!(outcome, "skip dirty f", "{label}");
    }
}

#[cfg(unix)]
#[test]
fn a_cron_update_goes_on_when_the_new_version_is_there_already() {
    let cases: [(&str, Edit); 4] = [
        ("in the file", |f, _| write(f, "new\n")),
        (
            "in the file, beside an unpushed commit of another",
            |f, git| {
                write(&f.with_file_name("other"), "mine\n");
                git(&["add", "other"]);
                commit_all(git);
                write(f, "new\n");
            },
        ),
        ("in the file, no index refresh by diff", |f, git| {
            git(&["config", "diff.autoRefreshIndex", "false"]);
            write(f, "new\n");
        }),
        ("in the file and staged", |f, git| {
            write(f, "new\n");
            git(&["add", "f"]);
        }),
    ];
    for (label, edit) in cases {
        let (outcome, _, after) = cron_with_edit(Some(b"new\n"), edit);
        assert_eq!(
            (outcome.as_str(), after.as_str()),
            ("ok update", "new"),
            "{label}"
        );
    }
}

#[cfg(unix)]
#[test]
fn update_leaves_a_config_that_would_stop_every_command_upstream() {
    // Every command reads the config first and stops when it is not valid. A
    // host that had pulled such a config could never pull its correction.
    let config = ".config/dot/config";
    let (scope, home, state) = client_pulling(
        "cli-update-bad-config",
        &[(config, b"version=1\nshdeps_update_policy=sometimes\n")],
    );
    let pulled = || std::fs::read_to_string(home.path().join(config)).expect("client config");
    for run in 0..2 {
        let (code, stderr, outcome) = cron_update(&home, &state);
        assert_eq!(code, Some(1), "run {run}: {stderr}");
        assert!(
            stderr.contains("the new config would stop every dot command: dot: config: shdeps_update_policy must be pinned or latest, found: sometimes"),
            "run {run}: {stderr}"
        );
        assert_eq!(
            outcome,
            "fail update repos:dotfiles (dot: config: shdeps_update_policy must be pinned or latest, found: sometimes)",
            "run {run}"
        );
        assert_eq!(pulled(), "version=1\n", "run {run}");
    }
    // `dot doctor` reads the reason from here.
    let record =
        std::fs::read_to_string(state.path().join("dot/update.last-failure")).expect("record");
    assert!(
        record.contains("\tdotfiles\tpull failed: dot: config: shdeps_update_policy must be"),
        "{record}"
    );

    let seed = scope.path().join("dotfiles-seed");
    seed_advance(&seed, config, b"version=1\nshdeps_update_policy=latest\n");
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(outcome, "ok update");
    assert_eq!(pulled(), "version=1\nshdeps_update_policy=latest\n");
}

#[cfg(unix)]
#[test]
fn update_leaves_a_config_that_is_a_link_upstream() {
    let (scope, home, state) = client_pulling("cli-update-link-config", &[("other", b"x\n")]);
    let seed = scope.path().join("dotfiles-seed");
    let config = seed.join(".config/dot/config");
    std::fs::remove_file(&config).expect("remove config");
    std::os::unix::fs::symlink("../../other", &config).expect("link config");
    seed_advance(&seed, "another", b"y\n");
    let (code, stderr, _) = cron_update(&home, &state);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("is not a regular file"), "{stderr}");
    assert!(!home.path().join("another").exists());
}

#[cfg(unix)]
#[test]
fn update_checks_the_pulled_config_however_its_folder_is_written() {
    for (label, folder, refused) in [
        ("slashes", "//./.config", true),
        // Nothing tells where `..` leads, so the pull goes on unchecked.
        ("parent", "/.config/../.config", false),
    ] {
        let (scope, home, state) = client_pulling(
            &format!("cli-update-config-{label}"),
            &[(
                ".config/dot/config",
                b"version=1\nshdeps_update_policy=latest\n",
            )],
        );
        let update = |home: &TempDir| {
            init_bin(home, &state)
                .env(
                    "XDG_CONFIG_HOME",
                    format!("{}{folder}", home.path().display()),
                )
                .args(["update", "--cron"])
                .output()
                .expect("cron update")
        };
        let output = update(&home);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(0), "{label}: {stderr}");

        let seed = scope.path().join("dotfiles-seed");
        seed_advance(
            &seed,
            ".config/dot/config",
            b"version=1\nshdeps_update_policy=x\n",
        );
        let output = update(&home);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(
            stderr.contains("the new config would stop every dot command"),
            refused,
            "{label}: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn update_pulling_a_newer_dot_config_key_stays_quiet_until_the_next_run() {
    // The run that pulls a key no suggestion explains converges cleanly
    // and silently: its Tools stage may be about to install the Dot that
    // knows the key. Only a key that outlives the run warns, once, at the
    // next invocation, which still converges cleanly.
    let (_scope, home, state) = client_pulling(
        "cli-update-newer-key",
        &[(".config/dot/config", b"version=1\nfuture_key=1\n")],
    );
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(!stderr.contains("dot: config:"), "{stderr}");
    assert_eq!(outcome, "ok update");
    assert_eq!(
        std::fs::read_to_string(home.path().join(".config/dot/config")).expect("pulled config"),
        "version=1\nfuture_key=1\n",
        "the run pulled the new key"
    );

    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stderr,
        "dot: config: warning: unknown key 'future_key' ignored (newer dot?)\n"
    );
    assert_eq!(outcome, "ok update");
}

#[cfg(unix)]
#[test]
fn update_pulling_a_misspelled_config_key_warns_once_and_records_degraded() {
    // The rest of the run uses the default the typo left behind, so the
    // run that pulls it says so right away and is not recorded as clean:
    // exit 1, `degraded update` with the key, and no last-success stamp.
    let (_scope, home, state) = client_pulling(
        "cli-update-typo-key",
        &[(".config/dot/config", b"version=1\ndefualt_profile=dev\n")],
    );
    let warning = "dot: config: warning: unknown key 'defualt_profile' ignored (did you mean 'default_profile'?)\n";
    for run in ["pulling", "next"] {
        let (code, stderr, outcome) = cron_update(&home, &state);
        assert_eq!(code, Some(1), "{run}: {stderr}");
        assert_eq!(stderr, warning, "{run}");
        assert_eq!(outcome, "degraded update config:defualt_profile", "{run}");
        let converged = std::fs::read_to_string(state.path().join("dot/update.last-converged"))
            .expect("convergence stamp");
        assert!(converged.ends_with(" config\n"), "{run}: {converged:?}");
        assert!(
            !state.path().join("dot/update.last-success").exists(),
            "{run}: a degraded run is not a success"
        );
    }
}

#[cfg(unix)]
#[test]
fn update_warns_about_a_pulled_typo_even_when_overlay_sync_then_fails() {
    // A failed overlay sync skips the pre-finalize reload, so the
    // post-base-pull reload is the only place this run can report the
    // typo it pulled. The run did not converge: `fail`, not `degraded`.
    let (_scope, home, state) = client_pulling(
        "cli-update-typo-sync-fail",
        &[
            (".config/dot/config", b"version=1\ndefualt_profile=dev\n"),
            (
                ".config/dot/overlays.d/10-missing.conf",
                b"url=file:///nonexistent/dot-test-missing-overlay.git\n",
            ),
        ],
    );
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stderr.matches("dot: config:").count(), 1, "{stderr}");
    assert!(
        stderr.contains(
            "dot: config: warning: unknown key 'defualt_profile' ignored (did you mean 'default_profile'?)\n"
        ),
        "{stderr}"
    );
    // The cause in the parentheses is worded by Git.
    assert!(
        outcome.starts_with("fail update repos:missing (")
            && outcome.contains("/nonexistent/dot-test-missing-overlay.git")
            && outcome.ends_with("), config:defualt_profile"),
        "{outcome}"
    );
}

/// Two filesystem-backed overlays for profile scenarios, outside `$HOME`.
/// Each publishes one file named after itself, so the links a run leaves
/// show which overlays it activated.
#[cfg(unix)]
struct LocalOverlays {
    _dir: TempDir,
    alpha: String,
    beta: String,
}

#[cfg(unix)]
fn local_overlays(label: &str) -> LocalOverlays {
    let dir = TempDir::new(&format!("{label}-overlays")).expect("overlay sources");
    let source = |name: &str| {
        let root = dir.path().join(name);
        std::fs::create_dir_all(root.join("home")).expect("overlay home");
        std::fs::write(root.join(format!("home/{name}.txt")), name).expect("overlay file");
        root.to_string_lossy().into_owned()
    };
    let (alpha, beta) = (source("alpha"), source("beta"));
    LocalOverlays {
        _dir: dir,
        alpha,
        beta,
    }
}

/// A profile client whose next base pull brings everything at once:
/// `base` selects `alpha`, `full` adds `beta`, and a root selector picks
/// `full`. Each `extra` is appended to the named fixture file (or becomes
/// a new file), so a scenario adds exactly one line to one strict file.
#[cfg(unix)]
fn profile_client(
    label: &str,
    overlays: &LocalOverlays,
    extra: &[(&str, &str)],
) -> (TempDir, TempDir, TempDir) {
    let mut files: Vec<(String, String)> = vec![
        (
            ".config/dot/overlays.d/10-alpha.conf".to_string(),
            format!("sync=none\npath={}\n", overlays.alpha),
        ),
        (
            ".config/dot/overlays.d/20-beta.conf".to_string(),
            format!("sync=none\npath={}\n", overlays.beta),
        ),
        (
            ".config/dot/profiles.d/base.conf".to_string(),
            "version=1\noverlays=alpha\n".to_string(),
        ),
        (
            ".config/dot/profiles.d/full.conf".to_string(),
            "version=1\nprofiles=base\noverlays=beta\n".to_string(),
        ),
        (
            ".config/dot/profile-selectors.d/00-default.conf".to_string(),
            "version=1\nprofile=full\n".to_string(),
        ),
    ];
    for (file, line) in extra {
        match files.iter_mut().find(|(name, _)| name == file) {
            Some(entry) => entry.1.push_str(line),
            None => files.push((file.to_string(), line.to_string())),
        }
    }
    let borrowed: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_bytes()))
        .collect();
    client_pulling(label, &borrowed)
}

/// Which fixture overlays a run left linked into `$HOME`.
#[cfg(unix)]
fn linked_overlays(home: &TempDir) -> Vec<&'static str> {
    ["alpha", "beta"]
        .into_iter()
        .filter(|name| {
            std::fs::symlink_metadata(home.path().join(format!("{name}.txt")))
                .is_ok_and(|meta| meta.file_type().is_symlink())
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn update_pulling_a_newer_profile_key_ignores_it_and_converges() {
    // A key from a newer Dot in a profile definition must not stop this
    // one: the run converges (so its Tools stage can still upgrade Dot),
    // keeps every known member, and says which key it ignored. Profile
    // files are read after the pull and act in the same run, so the
    // warning appears in every run that reads the key, not only the next.
    let overlays = local_overlays("cli-update-profile-key");
    let (_scope, home, state) = profile_client(
        "cli-update-profile-key",
        &overlays,
        &[(".config/dot/profiles.d/full.conf", "future_key=1\n")],
    );
    let warning = format!(
        "dot: profile: warning: {}/.config/dot/profiles.d/full.conf: unknown key 'future_key' ignored (newer dot?)\n",
        home.path().display()
    );
    for run in ["pulling", "next"] {
        let (code, stderr, outcome) = cron_update(&home, &state);
        assert_eq!(code, Some(0), "{run}: {stderr}");
        assert_eq!(stderr, warning, "{run}");
        assert_eq!(outcome, "ok update", "{run}");
        assert_eq!(linked_overlays(&home), ["alpha", "beta"], "{run}");
    }
}

/// What a held run prints after the key warnings (see `HOLD_WARNING`).
#[cfg(unix)]
fn held(warnings: &[String]) -> String {
    let mut text: String = warnings.iter().map(|line| format!("{line}\n")).collect();
    text.push_str(dot::update_engine::HOLD_WARNING);
    text.push('\n');
    text
}

#[cfg(unix)]
#[test]
fn update_holds_a_fresh_host_when_a_narrowing_selector_has_a_newer_key() {
    // A selector is a predicate, and a key this release does not know is
    // most likely one more condition, so the selector never matches. Here
    // it narrows this host to `base`; this release cannot know whether it
    // applies, so it holds the overlay set. A fresh host has nothing
    // installed, so nothing is activated from the uncertain selection.
    let overlays = local_overlays("cli-update-selector-key");
    let host = dot::platform::detect_host().expect("fixture host");
    let narrow = format!("version=1\nhost={host}\nprofile=base\nfuture_key=1\n");
    let (_scope, home, state) = profile_client(
        "cli-update-selector-key",
        &overlays,
        &[(".config/dot/profile-selectors.d/10-narrow.conf", &narrow)],
    );
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stderr,
        held(&[format!(
            "dot: profile: warning: {}/.config/dot/profile-selectors.d/10-narrow.conf: unknown key 'future_key'; selector skipped, profile 'base' selected (newer dot?)",
            home.path().display()
        )])
    );
    assert_eq!(outcome, "ok update");
    assert!(linked_overlays(&home).is_empty());
}

#[cfg(unix)]
#[test]
fn repo_commands_report_newer_keys_before_a_selection_error() {
    // A genuine tie among known selectors still fails, and the keys this
    // release read before it still explain what it could not use.
    let overlays = local_overlays("cli-status-selector-tie");
    let (_scope, home, state) = profile_client(
        "cli-status-selector-tie",
        &overlays,
        &[
            (
                ".config/dot/profile-selectors.d/10-tie.conf",
                "version=1\nprofile=base\n",
            ),
            (
                ".config/dot/profile-selectors.d/20-newer.conf",
                "version=1\nprofile=full\nfuture_key=1\n",
            ),
        ],
    );
    let (code, _, _) = cron_update(&home, &state);
    assert_eq!(code, Some(1), "the pulled tie fails the update");
    let status = init_bin(&home, &state)
        .arg("status")
        .output()
        .expect("status");
    assert_eq!(status.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&status.stderr),
        format!(
            "dot: profile: warning: {}/.config/dot/profile-selectors.d/20-newer.conf: unknown key 'future_key'; selector skipped (newer dot?)\n\
             dot: profile: equally specific selectors choose full and base\n",
            home.path().display()
        )
    );
}

#[cfg(unix)]
#[test]
fn update_holds_a_fresh_host_when_a_descriptor_has_a_newer_key() {
    // A descriptor decides what is cloned and linked. Activating it on a
    // partial reading could skip a restriction or a trust rule the newer
    // Dot applies, so the overlay is skipped (`selected-unsupported`) and
    // the run holds the overlay set. Discovery runs several times per
    // update; each warning still prints once.
    let overlays = local_overlays("cli-update-descriptor-key");
    let (_scope, home, state) = profile_client(
        "cli-update-descriptor-key",
        &overlays,
        &[(".config/dot/overlays.d/20-beta.conf", "future_key=1\n")],
    );
    let warning = format!(
        "dot: overlay: warning: {}/.config/dot/overlays.d/20-beta.conf: unknown key 'future_key'; overlay 'beta' skipped (newer dot?)",
        home.path().display()
    );
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stderr, held(std::slice::from_ref(&warning)));
    assert_eq!(outcome, "ok update");
    assert!(linked_overlays(&home).is_empty());

    // Doctor reports it as warning rows, not stderr lines; the repo
    // commands, which list overlays, say why one is missing.
    let doctor = init_bin(&home, &state)
        .arg("doctor")
        .output()
        .expect("doctor");
    let report = String::from_utf8_lossy(&doctor.stdout);
    assert_eq!(doctor.status.code(), Some(0), "{report}");
    for row in [
        "overlay set held: newer keys need a newer dot",
        "beta: selected but skipped: unknown descriptor key",
        "overlay symlinks not checked while the overlay set is held",
    ] {
        assert!(report.contains(row), "missing {row:?}: {report}");
    }
    assert!(doctor.stderr.is_empty(), "{:?}", doctor.stderr);
    let status = init_bin(&home, &state)
        .arg("status")
        .output()
        .expect("status");
    assert_eq!(status.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&status.stderr),
        format!("{warning}\n")
    );
}

#[cfg(unix)]
#[test]
fn a_release_continuation_skips_warnings_the_invocation_already_printed() {
    // A continuation that runs as another process (a release handoff)
    // receives the printed lines in `DOT_UPDATE_WARNED` and must not print
    // them again: config boundary keys, data-file keys, and the hold line.
    let overlays = local_overlays("cli-update-warned-handoff");
    let (_scope, home, state) = profile_client(
        "cli-update-warned-handoff",
        &overlays,
        &[
            (".config/dot/overlays.d/20-beta.conf", "future_key=1\n"),
            (".config/dot/config", "version=1\nfuture_key=1\n"),
        ],
    );
    let (code, first, _) = cron_update(&home, &state);
    assert_eq!(code, Some(0), "{first}");
    let (code, again, _) = cron_update(&home, &state);
    assert_eq!(code, Some(0), "{again}");
    assert!(
        again.contains("dot: config: warning: unknown key 'future_key'"),
        "{again}"
    );
    assert!(again.contains(dot::update_engine::HOLD_WARNING), "{again}");
    let handed = again.trim_end_matches('\n');
    let output = init_bin(&home, &state)
        .args(["update", "--cron"])
        .env(dot::update_engine::WARNED_ENV, handed)
        .output()
        .expect("continuation update");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert!(first.contains(dot::update_engine::HOLD_WARNING), "{first}");
}

#[cfg(unix)]
#[test]
fn update_holds_when_a_base_overlay_is_skipped() {
    // A skipped `base` overlay may hold personal selectors the newer Dot
    // reads, so the selection itself is unknown: the run holds before it
    // pulls anything.
    let overlays = local_overlays("cli-update-base-overlay-key");
    let (_scope, home, state) = profile_client(
        "cli-update-base-overlay-key",
        &overlays,
        &[(".config/dot/overlays.d/10-alpha.conf", "future_key=1\n")],
    );
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stderr,
        held(&[format!(
            "dot: overlay: warning: {}/.config/dot/overlays.d/10-alpha.conf: unknown key 'future_key'; overlay 'alpha' skipped (newer dot?)",
            home.path().display()
        )])
    );
    assert_eq!(outcome, "ok update");
    assert!(linked_overlays(&home).is_empty());
}

#[cfg(unix)]
#[test]
fn legacy_update_holds_when_a_local_descriptor_has_a_newer_key() {
    // Without profiles, `sync=none` descriptors still parse strictly and
    // get the same treatment; git descriptors keep their permissive,
    // warn-and-ignore parsing.
    let overlays = local_overlays("cli-update-legacy-key");
    let (_scope, home, state) = client_pulling(
        "cli-update-legacy-key",
        &[
            (
                ".config/dot/overlays.d/10-alpha.conf",
                format!("sync=none\npath={}\n", overlays.alpha).as_bytes(),
            ),
            (
                ".config/dot/overlays.d/20-beta.conf",
                format!("sync=none\npath={}\nfuture_key=1\n", overlays.beta).as_bytes(),
            ),
        ],
    );
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stderr,
        held(&[format!(
            "dot: overlay: warning: {}/.config/dot/overlays.d/20-beta.conf: unknown key 'future_key'; overlay 'beta' skipped (newer dot?)",
            home.path().display()
        )])
    );
    assert_eq!(outcome, "ok update");
    assert!(linked_overlays(&home).is_empty());
}

/// A profile client whose overlays are Git checkouts, so they carry real
/// lifecycle authority: `base` selects `alpha`, `full` adds `beta`, the
/// root selector picks `full`, and `beta` ships a `profile-deactivate`
/// entry point that leaves `$HOME/beta-retired` when it runs. Extensions
/// are enabled so retirement is live. The first update converges it.
#[cfg(unix)]
struct GitProfileClient {
    _overlays: TempDir,
    _scope: TempDir,
    home: TempDir,
    state: TempDir,
    base_seed: PathBuf,
    beta_seed: PathBuf,
    alpha_url: String,
}

#[cfg(unix)]
impl GitProfileClient {
    fn stage(label: &str, first: &[(&str, &str)]) -> Self {
        let overlays = TempDir::new(&format!("{label}-overlays")).expect("overlay origins");
        let overlay = |name: &str, extra: &[(&str, &[u8])]| {
            let (origin, seed, _branch) = seed_bare_origin(overlays.path(), name);
            std::fs::create_dir_all(seed.join("home")).expect("overlay home");
            seed_advance(&seed, &format!("home/{name}.txt"), name.as_bytes());
            for (file, body) in extra {
                if let Some(parent) = Path::new(file).parent() {
                    std::fs::create_dir_all(seed.join(parent)).expect("overlay parent");
                }
                seed_advance(&seed, file, body);
            }
            format!("file://{}", origin.display())
        };
        let alpha_url = overlay("alpha", &[]);
        let beta_url = overlay(
            "beta",
            &[(
                "dot/profile-deactivate",
                b"deactivate() { printf retired >\"$HOME/beta-retired\"; }\n",
            )],
        );
        let mut files: Vec<(String, String)> = vec![
            (
                ".config/dot/config".to_string(),
                "version=1\nextension_api=1\nextensions_dir=$HOME/extensions\n".to_string(),
            ),
            (
                ".config/dot/overlays.d/10-alpha.conf".to_string(),
                format!("url={alpha_url}\n"),
            ),
            (
                ".config/dot/overlays.d/20-beta.conf".to_string(),
                format!("url={beta_url}\n"),
            ),
            (
                ".config/dot/profiles.d/base.conf".to_string(),
                "version=1\noverlays=alpha\n".to_string(),
            ),
            (
                ".config/dot/profiles.d/full.conf".to_string(),
                "version=1\nprofiles=base\noverlays=beta\n".to_string(),
            ),
            (
                ".config/dot/profile-selectors.d/00-default.conf".to_string(),
                "version=1\nprofile=full\n".to_string(),
            ),
        ];
        for (file, line) in first {
            let entry = files
                .iter_mut()
                .find(|(name, _)| name == file)
                .expect("first-run extra targets a fixture file");
            entry.1.push_str(line);
        }
        let borrowed: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(name, body)| (name.as_str(), body.as_bytes()))
            .collect();
        let (scope, home, state) = client_pulling(label, &borrowed);
        let extensions = home.path().join("extensions");
        std::fs::create_dir_all(&extensions).expect("extensions directory");
        std::fs::set_permissions(&extensions, std::fs::Permissions::from_mode(0o700))
            .expect("private extensions directory");
        let base_seed = scope.path().join("dotfiles-seed");
        let beta_seed = overlays.path().join("beta-seed");
        GitProfileClient {
            _overlays: overlays,
            _scope: scope,
            home,
            state,
            base_seed,
            beta_seed,
            alpha_url,
        }
    }

    /// One `dot update --cron` with a Bash for the lifecycle hooks.
    fn update(&self) -> (Option<i32>, String, String) {
        let output = init_bin(&self.home, &self.state)
            .args(["update", "--cron"])
            .env("DOT_BASH", dot_test_support::bash())
            .output()
            .expect("cron update");
        let log =
            std::fs::read_to_string(self.state.path().join("dot/update.log")).unwrap_or_default();
        let last = log
            .lines()
            .last()
            .and_then(|line| line.split_once(' '))
            .map(|(_, outcome)| outcome.to_string())
            .unwrap_or_default();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
            last,
        )
    }

    fn publish(&self, file: &str, body: &str) {
        seed_advance(&self.base_seed, file, body.as_bytes());
    }

    fn retired(&self) -> bool {
        self.home.path().join("beta-retired").exists()
    }

    fn ledger(&self) -> String {
        std::fs::read_to_string(self.state.path().join("dot/profile-overlay-lifecycle-v1"))
            .unwrap_or_default()
    }

    fn path(&self, file: &str) -> String {
        format!("{}/{file}", self.home.path().display())
    }
}

#[cfg(unix)]
#[test]
fn update_holds_installed_overlays_when_a_base_descriptor_gains_a_newer_key() {
    // The owner's layout in miniature: one new key in the `base` overlay's
    // descriptor must not drop the host to nothing. The held run keeps
    // every installed link, runs no deactivation hook, keeps the ledger,
    // and exits 0; once the key is gone, normal convergence resumes.
    let client = GitProfileClient::stage("cli-hold-base-descriptor", &[]);
    let (code, stderr, _) = client.update();
    assert_eq!(code, Some(0), "setup: {stderr}");
    assert_eq!(linked_overlays(&client.home), ["alpha", "beta"]);
    let ledger = client.ledger();
    assert!(
        ledger.contains("beta|"),
        "beta holds lifecycle authority: {ledger:?}"
    );

    client.publish(
        ".config/dot/overlays.d/10-alpha.conf",
        &format!("url={}\nfuture_key=1\n", client.alpha_url),
    );
    // A held run pulls no overlay either.
    seed_advance(&client.beta_seed, "home/later.txt", b"later\n");
    let later = client.home.path().join(".dotfiles-beta/home/later.txt");
    let (code, stderr, outcome) = client.update();
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stderr,
        held(&[format!(
            "dot: overlay: warning: {}: unknown key 'future_key'; overlay 'alpha' skipped (newer dot?)",
            client.path(".config/dot/overlays.d/10-alpha.conf")
        )])
    );
    assert_eq!(outcome, "ok update");
    assert_eq!(linked_overlays(&client.home), ["alpha", "beta"]);
    assert!(!client.retired(), "a held run deactivated beta");
    assert_eq!(client.ledger(), ledger, "a held run changed the ledger");
    assert!(!later.exists(), "a held run pulled beta");

    client.publish(
        ".config/dot/overlays.d/10-alpha.conf",
        &format!("url={}\n", client.alpha_url),
    );
    let (code, stderr, outcome) = client.update();
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stderr, "");
    assert_eq!(outcome, "ok update");
    assert_eq!(linked_overlays(&client.home), ["alpha", "beta"]);
    assert!(!client.retired());
    assert!(later.exists(), "normal convergence pulls beta again");
}

#[cfg(unix)]
#[test]
fn update_holds_installed_overlays_when_the_root_selector_gains_a_newer_key() {
    let client = GitProfileClient::stage("cli-hold-root-selector", &[]);
    let (code, stderr, _) = client.update();
    assert_eq!(code, Some(0), "setup: {stderr}");
    assert_eq!(linked_overlays(&client.home), ["alpha", "beta"]);
    let ledger = client.ledger();

    client.publish(
        ".config/dot/profile-selectors.d/00-default.conf",
        "version=1\nprofile=full\nfuture_key=1\n",
    );
    let (code, stderr, outcome) = client.update();
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stderr,
        held(&[format!(
            "dot: profile: warning: {}: unknown key 'future_key'; selector skipped, profile 'base' selected (newer dot?)",
            client.path(".config/dot/profile-selectors.d/00-default.conf")
        )])
    );
    assert_eq!(outcome, "ok update");
    assert_eq!(linked_overlays(&client.home), ["alpha", "beta"]);
    assert!(!client.retired(), "a held run deactivated beta");
    assert_eq!(client.ledger(), ledger);
    // Doctor agrees: held, not a deactivation `dot update` should retry.
    let doctor = init_bin(&client.home, &client.state)
        .arg("doctor")
        .output()
        .expect("doctor");
    let report = String::from_utf8_lossy(&doctor.stdout);
    assert_eq!(doctor.status.code(), Some(0), "{report}");
    assert!(report.contains("overlay set held"), "{report}");
    assert!(!report.contains("deactivation pending"), "{report}");

    client.publish(
        ".config/dot/profile-selectors.d/00-default.conf",
        "version=1\nprofile=full\n",
    );
    let (code, stderr, _) = client.update();
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stderr, "");
    assert_eq!(linked_overlays(&client.home), ["alpha", "beta"]);
    assert!(!client.retired());

    // Control: a real deselection does run the hook, so the checks above
    // prove the held runs skipped it.
    client.publish(
        ".config/dot/profile-selectors.d/00-default.conf",
        "version=1\nprofile=base\n",
    );
    let (code, stderr, _) = client.update();
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(linked_overlays(&client.home), ["alpha"]);
    assert!(
        client.retired(),
        "deselecting beta runs its deactivation hook"
    );
}

#[cfg(unix)]
#[test]
fn update_activates_nothing_on_a_fresh_host_whose_selection_is_held() {
    // The first pull already carries the key: nothing is installed, and
    // nothing is activated from a selection this release cannot read.
    // Removing the key lets the next run converge normally.
    let client = GitProfileClient::stage(
        "cli-hold-fresh",
        &[(
            ".config/dot/profile-selectors.d/00-default.conf",
            "future_key=1\n",
        )],
    );
    let (code, stderr, outcome) = client.update();
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.ends_with(&held(&[])), "{stderr}");
    assert_eq!(outcome, "ok update");
    assert!(linked_overlays(&client.home).is_empty());
    assert_eq!(client.ledger(), "");

    client.publish(
        ".config/dot/profile-selectors.d/00-default.conf",
        "version=1\nprofile=full\n",
    );
    let (code, stderr, _) = client.update();
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(linked_overlays(&client.home), ["alpha", "beta"]);
}

#[cfg(unix)]
#[test]
fn update_rejects_a_misspelled_profile_key_with_a_suggestion() {
    // A near miss of a known key is almost certainly a typo (new keys are
    // kept more than two edits from existing ones), and ignoring it could
    // drop overlays and run their deactivation hooks. Profile files are
    // read after the base pull, so failing here cannot stop the host from
    // pulling a fix.
    let overlays = local_overlays("cli-update-profile-typo");
    let (_scope, home, state) = profile_client(
        "cli-update-profile-typo",
        &overlays,
        &[(".config/dot/profiles.d/full.conf", "overlay=alpha\n")],
    );
    let (code, stderr, outcome) = cron_update(&home, &state);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "dot: profile: {}/.config/dot/profiles.d/full.conf: unknown key: overlay (did you mean 'overlays'?)\n",
            home.path().display()
        )),
        "{stderr}"
    );
    assert_eq!(outcome, "fail update repos:overlays");
}

#[cfg(unix)]
#[test]
fn binary_init_warns_once_about_a_key_the_boundary_reported() {
    // The boundary and init's post-clone reload read the same file here
    // (an explicit XDG config home outside the clone), so a second
    // warning could only come from init forgetting what the boundary
    // already reported.
    let scope = TempDir::new("cli-init-warned-origin").expect("origin scope");
    let (origin, _seed, branch) = seed_bare_origin(scope.path(), "dotfiles");
    let config_home = scope.path().join("xdg-config");
    std::fs::create_dir_all(config_home.join("dot")).expect("config dir");
    std::fs::write(
        config_home.join("dot/config"),
        b"version=1\nfuture_key=1\ndefualt_profile=dev\n",
    )
    .expect("config");
    let home = TempDir::new("cli-init-warned-home").expect("home");
    let state = TempDir::new("cli-init-warned-state").expect("state");
    let url = format!("file://{}", origin.display());
    let output = init_bin(&home, &state)
        .args(["init", "--yes", "--branch", &branch, &url])
        .env("XDG_CONFIG_HOME", &config_home)
        .output()
        .expect("native init");
    let stderr = String::from_utf8_lossy(&output.stderr);
    // A typo neither fails init's convergence nor warns again from the
    // engine's own reloads.
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(stderr.matches("future_key").count(), 1, "{stderr}");
    assert_eq!(stderr.matches("defualt_profile").count(), 1, "{stderr}");
}

#[test]
fn binary_init_holds_the_operation_lock_and_read_only_modes_skip_it() {
    let home = TempDir::new("cli-init-lock-home").expect("home");
    let state = TempDir::new("cli-init-lock-state").expect("state");
    let log = dot::log::Log::new(false, false);
    let mut warnings = Vec::new();
    let guard = dot::update_lock::acquire(state.path(), false, &log, None, &mut warnings)
        .expect("hold fixture lock");

    let blocked = init_bin(&home, &state)
        .args(["init", "--bogus"])
        .output()
        .expect("run locked init");
    assert_eq!(
        blocked.status.code(),
        Some(dot::update_lock::EXIT_LOCK_BUSY)
    );
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("dot update already running"));

    for mode in ["--status", "--help", "-h"] {
        let probe = init_bin(&home, &state)
            .args(["init", mode])
            .output()
            .expect("run read-only init mode");
        assert_eq!(probe.status.code(), Some(0), "mode {mode}");
        assert!(
            !String::from_utf8_lossy(&probe.stderr).contains("already running"),
            "mode {mode} acquired the lock"
        );
    }
    guard.release(&log, &mut warnings);
}

#[test]
fn binary_init_adopts_and_converges_natively() {
    let scope = TempDir::new("cli-init-adopt-origin").expect("origin scope");
    let (origin, _seed, branch) = seed_bare_origin(scope.path(), "dotfiles");
    let home = TempDir::new("cli-init-adopt-home").expect("home");
    let state = TempDir::new("cli-init-adopt-state").expect("state");
    let url = format!("file://{}", origin.display());
    let clone = fixture_git()
        .args(["clone", "-q", "--branch", &branch, &url])
        .arg(home.path())
        .status()
        .expect("clone adopt fixture");
    assert!(clone.success());

    let before = semantic_tree(home.path(), true);
    let output = init_bin(&home, &state)
        .args(["init", "--yes", "--branch", &branch, &url])
        .env("DOT_INIT_SKIP_PROVIDER", "1")
        .env("DOT_BASH", "/definitely/missing/fallback")
        .output()
        .expect("run native adopt");
    assert_eq!(
        output.status.code(),
        Some(0),
        "native adopt failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after: Vec<_> = semantic_tree(home.path(), true)
        .into_iter()
        .filter(|(path, _)| path != ".cache/dotfiles/git-real")
        .collect();
    assert_eq!(after, before);
    assert!(state.path().join("dot/init/completed").is_file());
    assert!(!state.path().join("dot/init/transaction").exists());
}

#[test]
fn binary_init_adopts_legacy_separate_git_dir_natively() {
    let scope = TempDir::new("cli-init-adopt-separate-origin").expect("origin scope");
    let (origin, _seed, branch) = seed_bare_origin(scope.path(), "dotfiles");
    let home = TempDir::new("cli-init-adopt-separate-home").expect("home");
    let state = TempDir::new("cli-init-adopt-separate-state").expect("state");
    let url = format!("file://{}", origin.display());
    let git_dir = home.path().join(".dotfiles");
    let clone = fixture_git()
        .args(["clone", "-q", "--bare", &url])
        .arg(&git_dir)
        .status()
        .expect("clone separate fixture");
    assert!(clone.success());
    std::fs::write(home.path().join("tracked.txt"), b"v1\n").expect("materialize worktree");

    let output = init_bin(&home, &state)
        .args(["init", "--yes", "--branch", &branch, &url])
        .env("DOT_INIT_SKIP_PROVIDER", "1")
        .output()
        .expect("run native separate adoption");
    assert_eq!(
        output.status.code(),
        Some(0),
        "native separate adoption failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(state.path().join("dot/init/completed").is_file());
    assert!(!state.path().join("dot/init/transaction").exists());
    assert!(git_dir.is_dir());
}

#[test]
fn binary_init_resumes_live_transaction_and_converges_natively() {
    let scope = TempDir::new("cli-init-resume-origin").expect("origin scope");
    let (origin, _seed, branch) = seed_bare_origin(scope.path(), "dotfiles");
    let home = TempDir::new("cli-init-resume-home").expect("home");
    let state = TempDir::new("cli-init-resume-state").expect("state");
    let url = format!("file://{}", origin.display());
    let argv = ["init", "--yes", "--branch", &branch, &url];

    let initial = init_bin(&home, &state)
        .args(argv)
        .env("DOT_INIT_SKIP_PROVIDER", "1")
        .env("DOT_BASH", "/definitely/missing/fallback")
        .output()
        .expect("initial native init");
    assert_eq!(initial.status.code(), Some(0));
    let completed = state.path().join("dot/init/completed");
    let transaction = state.path().join("dot/init/transaction");
    std::fs::create_dir_all(&transaction).expect("transaction dir");
    std::fs::set_permissions(&transaction, std::fs::Permissions::from_mode(0o700))
        .expect("transaction permissions");
    let complete_record = std::fs::read(&completed).expect("completion record");
    let checkout_record = complete_record
        .windows(b"phase=complete\n".len())
        .position(|window| window == b"phase=complete\n")
        .map(|at| {
            let mut bytes = complete_record.clone();
            bytes.splice(
                at..at + b"phase=complete\n".len(),
                b"phase=checkout\n".iter().copied(),
            );
            bytes
        })
        .expect("complete phase");
    let record = transaction.join("record");
    std::fs::write(&record, checkout_record).expect("checkout record");
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600))
        .expect("record permissions");
    std::fs::remove_file(&completed).expect("remove completed marker");
    let before = semantic_tree(home.path(), true);

    let resumed = init_bin(&home, &state)
        .args(argv)
        .env("DOT_INIT_SKIP_PROVIDER", "1")
        .env("DOT_BASH", "/definitely/missing/fallback")
        .output()
        .expect("resume native init");
    assert_eq!(
        resumed.status.code(),
        Some(0),
        "native resume failed: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(semantic_tree(home.path(), true), before);
    assert!(completed.is_file());
    assert!(!transaction.exists());
    assert!(
        std::fs::read(completed)
            .expect("completed record")
            .windows(b"phase=complete\n".len())
            .any(|window| window == b"phase=complete\n")
    );
}

/// Synthetic file:// client for fetch/push/status/diff scenarios: a separate
/// base (`$HOME/.dotfiles`, bare,
/// one file:// origin, worktree materialized at `$HOME`) plus one
/// git overlay with a matching descriptor, all under one TempDir
/// scope. Origins and seed clones live beside — never inside — the
/// temporary home, so `status` sees only worktree files.
struct ReposClient {
    /// Temp scope owning every path below (held for the test).
    #[allow(dead_code)]
    scope: TempDir,
    home: PathBuf,
    xdg: PathBuf,
    base_git_dir: PathBuf,
    base_origin: PathBuf,
    base_seed: PathBuf,
    base_branch: String,
    overlay: PathBuf,
    overlay_origin: PathBuf,
    overlay_seed: PathBuf,
    overlay_branch: String,
}

/// Explicit native-update runtime for one staged repository fixture.
///
/// The map is deliberately complete for the native engine's environment
/// inputs. In particular, it points the topology publication and the XDG
/// state/config roots at this fixture rather than at the test process.
fn native_update_env(client: &ReposClient, state: &Path) -> BTreeMap<OsString, OsString> {
    let path = fixture_path();
    let tmp = std::env::var_os("TMPDIR").unwrap_or_else(|| OsString::from("/tmp"));
    BTreeMap::from([
        (OsString::from("HOME"), client.home.as_os_str().to_owned()),
        (
            OsString::from("XDG_CONFIG_HOME"),
            client.xdg.as_os_str().to_owned(),
        ),
        (
            OsString::from("XDG_STATE_HOME"),
            state.as_os_str().to_owned(),
        ),
        (OsString::from("PATH"), path),
        (
            OsString::from("BASH"),
            dot_test_support::bash().as_os_str().to_owned(),
        ),
        (OsString::from("TMPDIR"), tmp),
        (OsString::from("LC_ALL"), OsString::from("C")),
        (OsString::from("SHELL"), OsString::from("/bin/sh")),
        (OsString::from("DOT_GIT_REAL"), OsString::from("1")),
        (OsString::from("GIT_CONFIG_COUNT"), OsString::from("3")),
        (
            OsString::from("GIT_CONFIG_KEY_0"),
            OsString::from("core.hooksPath"),
        ),
        (
            OsString::from("GIT_CONFIG_VALUE_0"),
            OsString::from("/dev/null"),
        ),
        (
            OsString::from("GIT_CONFIG_KEY_1"),
            OsString::from("commit.gpgSign"),
        ),
        (
            OsString::from("GIT_CONFIG_VALUE_1"),
            OsString::from("false"),
        ),
        (
            OsString::from("GIT_CONFIG_KEY_2"),
            OsString::from("tag.gpgSign"),
        ),
        (
            OsString::from("GIT_CONFIG_VALUE_2"),
            OsString::from("false"),
        ),
        (
            OsString::from("DOT_SOURCE_ROOT"),
            OsString::from(env!("CARGO_MANIFEST_DIR")),
        ),
        (
            OsString::from("DOT_DEPENDENCY_PROVIDER"),
            OsString::from("none"),
        ),
        (
            OsString::from("DOT_UPDATE_RELOADS_SHELL"),
            OsString::from("0"),
        ),
    ])
}

/// Build an embedding Runtime with an explicit production-binary capability.
/// `app::run` never consults a process environment variable for this authority.
fn embedded_runtime(
    env: &BTreeMap<OsString, OsString>,
    cwd: &Path,
    executable: &Path,
) -> dot::app::Runtime {
    dot::app::Runtime::from_env(env, cwd)
        .expect("embedded runtime")
        .with_executable(
            dot::app::RuntimeExecutable::new(executable.to_path_buf())
                .expect("absolute runtime executable"),
        )
}

/// Use the default state location while keeping Git's launcher cache outside
/// the isolated home.
fn runtime_for_force_update(client: &ReposClient) -> dot::app::Runtime {
    let state = client.home.join(".local/state");
    let mut env = native_update_env(client, &state);
    env.remove(OsStr::new("XDG_STATE_HOME"));
    env.insert(
        OsString::from("XDG_CACHE_HOME"),
        client.scope.path().join("cache").into_os_string(),
    );
    embedded_runtime(&env, &client.home, Path::new(env!("CARGO_BIN_EXE_dot")))
}

/// A Runtime-only child environment with the explicit production-binary
/// capability required by the embedding boundary.
#[allow(clippy::too_many_arguments)]
fn runtime_for_native_update_with_process(
    client: &ReposClient,
    state: &Path,
    bin: &Path,
    tmp: &Path,
    marker: &str,
    wsl: Option<&str>,
    barrier: &Path,
    trace: &Path,
) -> dot::app::Runtime {
    let mut env = native_update_env(client, state);
    let parent_path = env.get(OsStr::new("PATH")).expect("native PATH");
    let mut entries = vec![bin.to_path_buf()];
    entries.extend(std::env::split_paths(parent_path));
    env.insert(
        OsString::from("PATH"),
        std::env::join_paths(entries).expect("shim PATH"),
    );
    env.insert(OsString::from("TMPDIR"), tmp.as_os_str().to_owned());
    env.insert(OsString::from("DOT_RUNTIME_MARKER"), OsString::from(marker));
    env.insert(
        OsString::from("DOT_RUNTIME_BARRIER"),
        barrier.as_os_str().to_owned(),
    );
    env.insert(
        OsString::from("DOT_RUNTIME_TRACE"),
        trace.as_os_str().to_owned(),
    );
    env.insert(
        OsString::from("DOT_RUNTIME_OVERLAY_PATH"),
        client.overlay.as_os_str().to_owned(),
    );
    for tool in ["git", "mv"] {
        env.insert(
            OsString::from(format!("DOT_RUNTIME_REAL_{}", tool.to_ascii_uppercase())),
            real_tool(tool).into_os_string(),
        );
    }
    match wsl {
        Some(value) => {
            env.insert(OsString::from("WSL_DISTRO_NAME"), OsString::from(value));
        }
        None => {
            env.remove(OsStr::new("WSL_DISTRO_NAME"));
        }
    }
    embedded_runtime(&env, &client.home, Path::new(env!("CARGO_BIN_EXE_dot")))
}

/// Test-only command recorder. It blocks only a real overlay Git command,
/// after fleet scratch is allocated; production code gets no test hook.
fn install_runtime_shims(bin: &Path) {
    std::fs::create_dir_all(bin).expect("shim bin dir");
    for tool in ["git", "mv"] {
        let variable = tool.to_ascii_uppercase();
        let script = format!(
            r#"#!/bin/sh
printf '%s|{tool}|%s|%s\n' "${{DOT_RUNTIME_MARKER-}}" "${{TMPDIR-}}" "${{WSL_DISTRO_NAME-}}" >> "${{DOT_RUNTIME_TRACE}}"
if [ '{tool}' = git ] && [ -n "${{DOT_RUNTIME_OVERLAY_PATH-}}" ]; then
    case "$*" in
        *"${{DOT_RUNTIME_OVERLAY_PATH}}"*ls-remote*)
            # The barrier below needs the foreground overlay fetch; refuse
            # the speculative probe so it cannot prove that fetch redundant.
            exit 2
            ;;
        *"${{DOT_RUNTIME_OVERLAY_PATH}}"*fetch*--no-write-fetch-head*)
            : > "${{DOT_RUNTIME_BARRIER}}/${{DOT_RUNTIME_MARKER}}-ready"
            while [ ! -e "${{DOT_RUNTIME_BARRIER}}/release" ]; do sleep 0.01; done
            ;;
    esac
fi
exec "${{DOT_RUNTIME_REAL_{variable}}}" "$@"
"#,
        );
        let path = bin.join(tool);
        dot_test_support::install_fixture_executable(&path, script, 0o755).expect("install shim");
    }
}

/// Keep Git configuration independent of developer hooks and signing policy.
fn isolate_git_config(command: &mut Command) {
    command
        .env("GIT_CONFIG_COUNT", "3")
        .env("GIT_CONFIG_KEY_0", "core.hooksPath")
        .env("GIT_CONFIG_VALUE_0", "/dev/null")
        .env("GIT_CONFIG_KEY_1", "commit.gpgSign")
        .env("GIT_CONFIG_VALUE_1", "false")
        .env("GIT_CONFIG_KEY_2", "tag.gpgSign")
        .env("GIT_CONFIG_VALUE_2", "false");
}

fn wait_for_runtime_workers(barrier: &Path, markers: &[&str]) -> bool {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if markers
            .iter()
            .all(|marker| barrier.join(format!("{marker}-ready")).exists())
        {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Wait until a producer has both created and populated its readiness file.
/// Existence alone races with the producer's open/truncate/write sequence.
fn wait_for_child_marker(child: &mut TestChildGuard, path: &Path) -> bool {
    // Full-suite contention can make a complete update traverse many owned
    // process sessions before reaching the injected worker. Poll the actual
    // readiness condition with a generous bound, while stopping immediately
    // if the child has already failed.
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0) {
            return true;
        }
        if child.exited_wnowait().unwrap_or(false) {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Snapshot semantic user/state files while excluding repository internals and
/// obsolete bootstrap metadata that are outside the tested operation.
fn semantic_tree(root: &Path, home_tree: bool) -> Vec<(String, Vec<u8>)> {
    if !root.is_dir() {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("semantic tree dir") {
            let entry = entry.expect("semantic tree entry");
            let path = entry.path();
            let kind = entry.file_type().expect("semantic tree type");
            let relative = path
                .strip_prefix(root)
                .expect("semantic child")
                .to_string_lossy()
                .into_owned();
            // The obsolete Bash bootstrap and the any-trigger last-run
            // stamp (its epoch and trigger change on every run) are not
            // converged state.
            let bootstrap = if home_tree {
                relative == ".local/state/dot/bash-v1"
                    || relative == ".local/state/dot/update.last-run"
                    || relative == ".local/state/dot/operation.lock"
                    || relative == ".local/state/dot/operation.waiting"
            } else {
                relative == "dot/bash-v1"
                    || relative == "dot/update.last-run"
                    || relative == "dot/operation.lock"
                    || relative == "dot/operation.waiting"
            };
            let checkout = home_tree
                && path.file_name().is_some_and(|name| {
                    name == ".git" || name == ".dotfiles" || name == ".dot-backup"
                });
            if kind.is_dir() {
                if !checkout {
                    stack.push(path);
                }
            } else if (kind.is_file() || kind.is_symlink()) && !checkout && !bootstrap {
                entries.push((relative, std::fs::read(path).unwrap_or_default()));
            }
        }
    }
    entries.sort();
    entries
}

/// Ambient values that an embedded invocation must not capture or change. The
/// test never writes them: preserving this snapshot proves explicit runtimes
/// are isolated even while they run concurrently.
fn native_parent_snapshot() -> BTreeMap<OsString, Option<OsString>> {
    [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "DOT_QUIET",
        "DOT_FORCE",
        "DOT_VERBOSE",
        "DOT_OVERLAY_LINKS_FROZEN",
        "DOT_BASE_TOPOLOGY",
        "DOT_CLIENT_GIT_DIR",
        "PREFIX",
        "PATH",
        "TMPDIR",
        "SHELL",
        "WSL_DISTRO_NAME",
    ]
    .into_iter()
    .map(|key| (OsString::from(key), std::env::var_os(key)))
    .collect()
}

/// Run `git -C dir args` silenced, asserting success. Fixed
/// author/committer dates keep fixture SHAs deterministic.
fn repos_git(dir: &Path, args: &[&str]) {
    let status = fixture_git()
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .env("DOT_GIT_REAL", "1")
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00+00:00")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+00:00")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn fixture git");
    assert!(status.success(), "git {args:?} in {}", dir.display());
}

/// Run `git --git-dir=<git_dir> --work-tree=<work> args` silenced
/// (separate-topology base fixtures), asserting success.
fn repos_git_prefix(git_dir: &Path, work: &Path, args: &[&str]) {
    let status = fixture_git()
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", work.display()))
        .args(args)
        .env("DOT_GIT_REAL", "1")
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00+00:00")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+00:00")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn fixture prefix git");
    assert!(
        status.success(),
        "prefix git {args:?} in {}",
        git_dir.display()
    );
}

/// Capture output from a separate-topology base worktree without refreshing
/// its index through porcelain status. Cancellation tests use this to retain
/// an mtime-only dirty sentinel until the engine either normalizes it or exits.
fn repos_git_prefix_output(
    git_dir: &Path,
    work: &Path,
    args: &[&str],
) -> std::io::Result<std::process::Output> {
    let mut command = fixture_git();
    command
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", work.display()))
        .args(args)
        .env("DOT_GIT_REAL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
}

/// Capture one `git -C dir args` stdout line, trimmed.
fn repos_git_line(dir: &Path, args: &[&str]) -> String {
    let output = fixture_git()
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("DOT_GIT_REAL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .expect("spawn fixture git");
    assert!(output.status.success(), "git {args:?} in {}", dir.display());
    String::from_utf8(output.stdout)
        .expect("git line UTF-8")
        .trim_end_matches('\n')
        .to_string()
}

/// Seed a bare file:// origin with one commit via a scratch clone.
/// Returns the origin path and its branch name (queried, never
/// assumed: the default branch depends on the machine git).
fn seed_bare_origin(scope: &Path, name: &str) -> (PathBuf, PathBuf, String) {
    let origin = scope.join(format!("{name}.git"));
    std::fs::create_dir_all(&origin).expect("origin dir");
    repos_git(&origin, &["init", "--bare", "-q"]);
    let seed = scope.join(format!("{name}-seed"));
    let status = fixture_git()
        .arg("clone")
        .arg("-q")
        .arg(&origin)
        .arg(&seed)
        .env("DOT_GIT_REAL", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("clone seed");
    assert!(status.success(), "clone seed {}", seed.display());
    std::fs::write(seed.join("tracked.txt"), b"v1\n").expect("seed file");
    repos_git(
        &seed,
        &["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"],
    );
    repos_git(
        &seed,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "seed",
        ],
    );
    repos_git(&seed, &["push", "-q", "origin", "HEAD"]);
    let branch = repos_git_line(&seed, &["symbolic-ref", "--short", "HEAD"]);
    (origin, seed, branch)
}

/// Commit one more file revision on a seed clone and push it, so
/// the client falls behind its file:// origin.
fn seed_advance(seed: &Path, file: &str, body: &[u8]) {
    std::fs::write(seed.join(file), body).expect("advance file");
    repos_git(
        seed,
        &["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"],
    );
    repos_git(
        seed,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "advance",
        ],
    );
    repos_git(seed, &["push", "-q", "origin", "HEAD"]);
}

/// Stage the full client: bare file:// origins, a separate
/// base cloned bare into `$HOME/.dotfiles` (single origin, valid
/// branch, worktree checked out at `$HOME` tracking its origin),
/// and one overlay clone with a matching descriptor under a temporary
/// XDG config home (kept outside `$HOME` so status stays clean).
fn stage_repos_client() -> ReposClient {
    let scope = TempDir::new("cli-repos").expect("repos scope");
    let home = scope.path().join("home");
    let xdg = scope.path().join("xdg");
    let origins = scope.path().join("origins");
    std::fs::create_dir_all(&home).expect("fixture home");
    let (base_origin, base_seed, base_branch) = seed_bare_origin(&origins, "dotfiles");
    let base_url = format!("file://{}", base_origin.display());
    let base_git_dir = home.join(".dotfiles");
    std::fs::create_dir_all(&base_git_dir).expect("base git dir");
    repos_git(&base_git_dir, &["init", "--bare", "-q"]);
    repos_git(&base_git_dir, &["config", "remote.origin.url", &base_url]);
    repos_git(
        &base_git_dir,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    repos_git_prefix(&base_git_dir, &home, &["fetch", "-q", "origin"]);
    repos_git_prefix(
        &base_git_dir,
        &home,
        &[
            "checkout",
            "-q",
            "-b",
            &base_branch,
            &format!("origin/{base_branch}"),
        ],
    );
    let (overlay_origin, overlay_seed, overlay_branch) = seed_bare_origin(&origins, "alpha");
    let overlay_url = format!("file://{}", overlay_origin.display());
    let confd = xdg.join("dot/overlays.d");
    std::fs::create_dir_all(&confd).expect("overlay conf dir");
    std::fs::write(confd.join("10-alpha.conf"), format!("url={overlay_url}\n"))
        .expect("overlay descriptor");
    let overlay = home.join(".dotfiles-alpha");
    let status = fixture_git()
        .arg("clone")
        .arg("-q")
        .arg(&overlay_url)
        .arg(&overlay)
        .env("DOT_GIT_REAL", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("clone overlay");
    assert!(status.success(), "clone overlay {}", overlay.display());
    ReposClient {
        scope,
        home,
        xdg,
        base_git_dir,
        base_origin,
        base_seed,
        base_branch,
        overlay,
        overlay_origin,
        overlay_seed,
        overlay_branch,
    }
}

/// Controlled environment for repo scenarios. The topology publication and
/// one `.env` entry per variable make every input explicit.
fn repos_env(cmd: &mut Command, client: &ReposClient) {
    let repo = env!("CARGO_MANIFEST_DIR");
    let path = fixture_path();
    let tmpdir = std::env::var_os("TMPDIR")
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/tmp"));
    let shim_cache = PathBuf::from(&tmpdir).join("dot-git-shim-cache");
    cmd.env_clear()
        .env("LC_ALL", "C")
        .env("PATH", &path)
        .env("BASH", dot_test_support::bash())
        .env("TMPDIR", &tmpdir)
        // Pin the reload hint independently of the machine's login shell.
        .env("SHELL", "/bin/sh")
        .env("HOME", &client.home)
        .env("XDG_CONFIG_HOME", &client.xdg)
        .env("XDG_CACHE_HOME", &shim_cache)
        .env("DOT_GIT_REAL", "1")
        // Status is read-only. Prevent Git from briefly creating index.lock
        // inside the worktree's separate .dotfiles directory, where another
        // status process can otherwise observe it as an untracked path.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("DOT_SOURCE_ROOT", repo)
        .current_dir(&client.home);
    isolate_git_config(cmd);
}

#[cfg(target_os = "macos")]
fn public_hook_command() -> Command {
    let mut cmd = Command::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/lib/dot/public/test-timeout-v1"
    ));
    // The existing timeout supervisor owns, bounds, terminates, and reaps the
    // complete child session. Nested shell workers can therefore inherit that
    // group instead of asking macOS Bash to create another group after a
    // short-lived worker has crossed exec and racing with `setpgid`.
    cmd.arg("120s").arg(dot_test_support::bash());
    cmd
}

#[cfg(not(target_os = "macos"))]
#[test]
fn public_hook_command_uses_no_extra_runtime_dependency() {
    let cmd = public_hook_command();
    assert_eq!(cmd.get_program(), dot_test_support::bash());
    assert!(
        cmd.get_envs()
            .all(|(key, _)| key != "DOT_CLEANUP_INHERIT_GROUP")
    );
}

#[cfg(not(target_os = "macos"))]
fn public_hook_command() -> Command {
    Command::new(dot_test_support::bash())
}

#[cfg(target_os = "macos")]
fn inherit_supervised_group(cmd: &mut Command) {
    cmd.env("DOT_CLEANUP_INHERIT_GROUP", "1");
}

#[test]
fn repo_commands_disable_optional_git_locks() {
    let client = stage_repos_client();
    let mut command = bin();
    repos_env(&mut command, &client);
    let value = command
        .get_envs()
        .find(|(key, _)| *key == "GIT_OPTIONAL_LOCKS")
        .and_then(|(_, value)| value);
    assert_eq!(value, Some(OsStr::new("0")));
}

#[test]
fn ambient_topology_cannot_authorize_an_uninitialized_checkout() {
    let scope = TempDir::new("repo-topology-injection").expect("fixture");
    let home = scope.path().join("home");
    let xdg = scope.path().join("xdg");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(xdg.join("dot/overlays.d")).expect("overlay config");
    std::fs::write(xdg.join("dot/overlays.d/bad.conf"), b"url=x\nsync=hg\n")
        .expect("invalid descriptor");
    repos_git(&home, &["init", "-q"]);
    std::fs::write(home.join("tracked"), b"content\n").expect("tracked file");
    repos_git(&home, &["add", "tracked"]);
    repos_git(&home, &["commit", "-qm", "seed"]);

    for command in ["fetch", "push", "status", "diff"] {
        let output = bin()
            .arg(command)
            .env_clear()
            .env("LC_ALL", "C")
            .env("PATH", fixture_path())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("DOT_SOURCE_ROOT", env!("CARGO_MANIFEST_DIR"))
            .env("DOT_BASE_TOPOLOGY", "ordinary")
            .env("DOT_CLIENT_GIT_DIR", home.join(".git"))
            .current_dir(&home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run repo command");
        assert_eq!(
            output.status.code(),
            Some(1),
            "{command} accepted injection"
        );
        assert_eq!(
            output.stderr, b"dot: ordinary HOME checkout requires a completed dot init identity\n",
            "{command} diagnostic"
        );
    }

    for command in ["cron", "frobnicate"] {
        let output = bin()
            .arg(command)
            .env_clear()
            .env("LC_ALL", "C")
            .env("PATH", fixture_path())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("DOT_SOURCE_ROOT", env!("CARGO_MANIFEST_DIR"))
            .current_dir(&home)
            .output()
            .expect("run pre-dispatch command");
        assert_eq!(output.status.code(), Some(1), "{command} code");
        assert_eq!(
            output.stderr, b"dot: ordinary HOME checkout requires a completed dot init identity\n",
            "{command} identity precedence"
        );
    }
}

#[test]
fn init_help_validates_an_existing_identity_record() {
    let scope = TempDir::new("init-help-identity").expect("fixture");
    let home = scope.path().join("home");
    let state = scope.path().join("state");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(state.join("dot/init")).expect("init state");
    std::fs::write(state.join("dot/init/completed"), b"malformed\n").expect("record");
    let output = bin()
        .args(["init", "--help"])
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", fixture_path())
        .env("HOME", &home)
        .env("XDG_STATE_HOME", &state)
        .env("DOT_SOURCE_ROOT", env!("CARGO_MANIFEST_DIR"))
        .current_dir(&home)
        .output()
        .expect("run init help");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        b"dot: malformed initialization identity record\n"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn public_hook_command_owns_one_inherited_process_group() {
    let mut cmd = public_hook_command();
    cmd.args([
        "-c",
        "parent=$(ps -o pgid= -p $$ | tr -d ' '); child=$(bash -c 'ps -o pgid= -p $$ | tr -d \" \"'); printf '%s|%s|%s|%s' \"$DOT_CLEANUP_INHERIT_GROUP\" \"$$\" \"$parent\" \"$child\"",
    ]);
    inherit_supervised_group(&mut cmd);
    let output = cmd.output().expect("run isolated hook process probe");
    assert!(
        output.status.success(),
        "probe status: {:?}; stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).expect("probe UTF-8");
    let mut fields = text.split('|');
    assert_eq!(fields.next(), Some("1"), "inherit marker: {text}");
    let pid = fields.next().expect("shell pid");
    let parent = fields.next().expect("parent process group");
    let child = fields.next().expect("child process group");
    assert!(
        [pid, parent, child]
            .iter()
            .all(|value| value.parse::<u32>().is_ok_and(|value| value > 0)),
        "valid numeric process identities: {text}; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(parent, pid, "hook shell must lead its group: {text}");
    assert_eq!(child, parent, "child process group: {text}");
    assert!(fields.next().is_none(), "unexpected probe fields: {text}");
}

/// Run one repository command in its isolated fixture.
fn repos_run(client: &ReposClient, argv: &[&str]) -> std::process::Output {
    let mut cmd = bin();
    for arg in argv {
        cmd.arg(arg);
    }
    repos_env(&mut cmd, client);
    cmd.current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.output().expect("run repository command")
}

#[path = "support/repos_terminal.rs"]
mod repos_terminal;

#[test]
fn repos_status_clean_reports_both_repositories() {
    let client = stage_repos_client();
    let output = repos_run(&client, &["status"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("==> dotfiles"),
        "status sees the base: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("==> alpha dotfiles"),
        "status sees the overlay: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn repos_status_uses_default_profile_from_loaded_config() {
    let client = stage_repos_client();
    let dot = client.xdg.join("dot");
    let profiles = dot.join("profiles.d");
    std::fs::create_dir_all(&profiles).expect("profile directory");
    std::fs::write(dot.join("config"), b"version=1\ndefault_profile=dev\n").expect("dot config");
    std::fs::write(profiles.join("base.conf"), b"version=1\noverlays=beta\n")
        .expect("base profile");
    std::fs::write(profiles.join("dev.conf"), b"version=1\noverlays=alpha\n").expect("dev profile");
    std::fs::write(
        dot.join("overlays.d/20-beta.conf"),
        format!("url=file://{}\n", client.overlay_origin.display()),
    )
    .expect("beta descriptor");

    let output = repos_run(&client, &["status"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("==> alpha dotfiles"),
        "configured dev profile must select alpha: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn repos_status_dirty_reports_base_and_overlay_changes() {
    let client = stage_repos_client();
    // Base: modified tracked file plus one untracked file.
    std::fs::write(client.home.join("tracked.txt"), b"v1-dirty\n").expect("dirty base");
    std::fs::write(client.home.join("new.txt"), b"untracked\n").expect("untracked base");
    // Overlay: modified tracked file.
    std::fs::write(client.overlay.join("tracked.txt"), b"v1-dirty\n").expect("dirty overlay");
    let output = repos_run(&client, &["status", "--short"]);
    assert_eq!(output.status.code(), Some(0), "status code");
    assert_eq!(
        output.stdout,
        b"==> dotfiles\n M tracked.txt\n?? .dotfiles-alpha/\n?? .dotfiles/\n?? new.txt\n\n==> alpha dotfiles\n M tracked.txt\n"
    );
    assert_eq!(
        output
            .stdout
            .windows(b" M tracked.txt\n".len())
            .filter(|row| *row == b" M tracked.txt\n")
            .count(),
        2
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn repos_status_reports_ahead_and_behind_branches() {
    let client = stage_repos_client();
    // Base moves ahead of its origin.
    std::fs::write(client.home.join("tracked.txt"), b"v1-ahead\n").expect("ahead file");
    repos_git_prefix(
        &client.base_git_dir,
        &client.home,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "add",
            "tracked.txt",
        ],
    );
    repos_git_prefix(
        &client.base_git_dir,
        &client.home,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "ahead",
        ],
    );
    // Overlay falls behind its origin (fetch refreshes the
    // remote-tracking ref so plain `status` reports behind).
    seed_advance(&client.overlay_seed, "tracked.txt", b"v1-origin\n");
    repos_git(&client.overlay, &["fetch", "-q", "origin"]);
    let output = repos_run(&client, &["status"]);
    assert_eq!(output.status.code(), Some(0), "status code");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(text.contains("ahead"), "reports ahead: {text}");
    assert!(text.contains("behind"), "reports behind: {text}");
    assert!(
        !text.contains(".dotfiles/index"),
        "fixture must not track its own Git metadata: {text}",
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn repos_status_forwards_extra_arguments() {
    let client = stage_repos_client();
    std::fs::write(client.home.join("tracked.txt"), b"v1-dirty\n").expect("dirty base");
    let output = repos_run(&client, &["status", "--short", "--branch"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(has_bytes(&output.stdout, b"## "));
    assert!(has_bytes(&output.stdout, b" M tracked.txt\n"));
    assert!(output.stderr.is_empty());
}

#[test]
fn repos_diff_dirty_reports_base_and_overlay_hunks() {
    let client = stage_repos_client();
    // Base dirty (shows a hunks), overlay clean (header only).
    std::fs::write(client.home.join("tracked.txt"), b"v1\nv2\n").expect("dirty base");
    std::fs::write(client.overlay.join("tracked.txt"), b"v1\nv2\n").expect("dirty overlay");
    let output = repos_run(&client, &["diff"]);
    assert_eq!(output.status.code(), Some(0), "diff code");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("==> dotfiles"),
        "diff sees the base",
    );
    assert!(has_bytes(&output.stdout, b"==> alpha dotfiles\n"));
    assert_eq!(
        output
            .stdout
            .windows(b"+v2\n".len())
            .filter(|row| *row == b"+v2\n")
            .count(),
        2
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn repos_diff_clean_prints_headers_without_hunks() {
    let client = stage_repos_client();
    let output = repos_run(&client, &["diff"]);
    assert_eq!(output.status.code(), Some(0), "diff code");
    // No hunks anywhere: headers only, no git output.
    assert_eq!(output.stdout, b"==> dotfiles\n\n==> alpha dotfiles\n");
    assert!(output.stderr.is_empty(), "clean diff is silent on stderr");
}

/// Capture one separate-topology `git --git-dir/--work-tree` stdout
/// line, trimmed.
fn repos_prefix_line(git_dir: &Path, work: &Path, args: &[&str]) -> String {
    let output = fixture_git()
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", work.display()))
        .args(args)
        .env("DOT_GIT_REAL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .expect("spawn fixture prefix git");
    assert!(
        output.status.success(),
        "prefix git {args:?} in {}",
        git_dir.display()
    );
    String::from_utf8(output.stdout)
        .expect("git line UTF-8")
        .trim_end_matches('\n')
        .to_string()
}

#[test]
fn repos_fetch_updates_both_remote_tracking_refs() {
    let client = stage_repos_client();
    // Both origins advance while the client stays stale, so `fetch`
    // prints its update lines on both repos.
    seed_advance(&client.base_seed, "tracked.txt", b"v1-origin\n");
    seed_advance(&client.overlay_seed, "tracked.txt", b"v1-origin\n");
    let base_before = repos_prefix_line(
        &client.base_git_dir,
        &client.home,
        &[
            "rev-parse",
            &format!("refs/remotes/origin/{}", client.base_branch),
        ],
    );
    let overlay_before = repos_git_line(
        &client.overlay,
        &[
            "rev-parse",
            &format!("refs/remotes/origin/{}", client.overlay_branch),
        ],
    );
    let output = repos_run(&client, &["fetch"]);
    assert_eq!(output.status.code(), Some(0), "fetch code");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("From file://"),
        "fetch reports its remotes: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        output.stdout,
        b"==> Fetching dotfiles...\n==> Fetching alpha dotfiles...\n"
    );
    assert_ne!(
        repos_prefix_line(
            &client.base_git_dir,
            &client.home,
            &[
                "rev-parse",
                &format!("refs/remotes/origin/{}", client.base_branch)
            ]
        ),
        base_before
    );
    assert_ne!(
        repos_git_line(
            &client.overlay,
            &[
                "rev-parse",
                &format!("refs/remotes/origin/{}", client.overlay_branch)
            ]
        ),
        overlay_before
    );
}

#[test]
fn repos_push_updates_both_origins_and_tracking_refs() {
    let client = stage_repos_client();
    // Both repos move ahead of their origins.
    std::fs::write(client.home.join("tracked.txt"), b"v1-ahead\n").expect("ahead base");
    repos_git_prefix(
        &client.base_git_dir,
        &client.home,
        &["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"],
    );
    repos_git_prefix(
        &client.base_git_dir,
        &client.home,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "ahead",
        ],
    );
    std::fs::write(client.overlay.join("tracked.txt"), b"v1-ahead\n").expect("ahead overlay");
    repos_git(
        &client.overlay,
        &["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"],
    );
    repos_git(
        &client.overlay,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "ahead",
        ],
    );
    // Save the origin and remote-tracking refs the push advances.
    let base_origin_before = repos_git_line(
        &client.base_origin,
        &["rev-parse", &format!("refs/heads/{}", client.base_branch)],
    );
    let base_tracking_before = repos_prefix_line(
        &client.base_git_dir,
        &client.home,
        &[
            "rev-parse",
            &format!("refs/remotes/origin/{}", client.base_branch),
        ],
    );
    let overlay_origin_before = repos_git_line(
        &client.overlay_origin,
        &[
            "rev-parse",
            &format!("refs/heads/{}", client.overlay_branch),
        ],
    );
    let overlay_tracking_before = repos_git_line(
        &client.overlay,
        &[
            "rev-parse",
            &format!("refs/remotes/origin/{}", client.overlay_branch),
        ],
    );
    let output = repos_run(&client, &["push"]);
    assert_eq!(output.status.code(), Some(0), "push code");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("To file://"),
        "push reports its remotes: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        output.stdout,
        b"==> Pushing dotfiles...\n==> Pushing alpha dotfiles...\n"
    );
    assert_ne!(
        repos_git_line(
            &client.base_origin,
            &["rev-parse", &format!("refs/heads/{}", client.base_branch)]
        ),
        base_origin_before
    );
    assert_ne!(
        repos_prefix_line(
            &client.base_git_dir,
            &client.home,
            &[
                "rev-parse",
                &format!("refs/remotes/origin/{}", client.base_branch)
            ]
        ),
        base_tracking_before
    );
    assert_ne!(
        repos_git_line(
            &client.overlay_origin,
            &[
                "rev-parse",
                &format!("refs/heads/{}", client.overlay_branch)
            ]
        ),
        overlay_origin_before
    );
    assert_ne!(
        repos_git_line(
            &client.overlay,
            &[
                "rev-parse",
                &format!("refs/remotes/origin/{}", client.overlay_branch)
            ]
        ),
        overlay_tracking_before
    );
}

#[test]
fn repos_push_rejects_non_fast_forward_base() {
    let client = stage_repos_client();
    // Diverge the base: a local commit plus an origin advance the
    // client never fetches, so the base push is rejected. The
    // dispatcher text ignores kernel status, but production runs
    // under `set -euo pipefail`, so the failing kernel exits the
    // process with its own code on both sides.
    std::fs::write(client.home.join("tracked.txt"), b"v1-local\n").expect("local base");
    repos_git_prefix(
        &client.base_git_dir,
        &client.home,
        &["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"],
    );
    repos_git_prefix(
        &client.base_git_dir,
        &client.home,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "local",
        ],
    );
    seed_advance(&client.base_seed, "tracked.txt", b"v1-origin\n");
    let output = repos_run(&client, &["push"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "rejected base push exits 1: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("rejected"),
        "reports the rejection: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(output.stdout, b"==> Pushing dotfiles...\n");
}

#[test]
fn repos_resolve_failure_reports_invalid_sync_value() {
    let client = stage_repos_client();
    // An invalid descriptor fails overlay resolution before any
    // repository command runs.
    std::fs::write(
        client.xdg.join("dot/overlays.d/90-bad.conf"),
        b"url=x\nsync=hg\n",
    )
    .expect("bad descriptor");
    let output = repos_run(&client, &["status"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "resolve-failure code: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(output.stdout.is_empty());
    assert_eq!(
        scrub_scope(&output.stderr, client.scope.path()),
        b"  warning: invalid overlay descriptor @SCOPE@/xdg/dot/overlays.d/90-bad.conf: unknown sync value: hg\n"
    );
}

#[test]
fn repos_status_without_topology_is_silent() {
    // No base repo and no descriptors: resolution succeeds empty
    // and every repository operation no-ops. No topology is exported.
    let scope = TempDir::new("cli-repos-empty").expect("empty scope");
    let home = scope.path().join("home");
    let xdg = scope.path().join("xdg");
    std::fs::create_dir_all(&home).expect("fixture home");
    let repo = env!("CARGO_MANIFEST_DIR");
    let path = fixture_path();
    let tmpdir = std::env::var_os("TMPDIR")
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/tmp"));
    let mut command = bin();
    command.arg("status");
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", &path)
        .env("TMPDIR", &tmpdir)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("DOT_GIT_REAL", "1")
        .env("DOT_SOURCE_ROOT", repo)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    isolate_git_config(&mut command);
    let output = command.output().expect("run dot status");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"");
    assert_eq!(output.stderr, b"");
}

#[test]
fn binary_init_fresh_failures_do_not_publish_state() {
    let home = TempDir::new("cli-init-failures").expect("test home");
    let state = TempDir::new("cli-init-failures-state").expect("test state");
    for argv in [
        &["init", "--branch", "main", "file:///nonexistent-origin.git"][..],
        &["init", "--bogus"][..],
    ] {
        let output = init_bin(&home, &state)
            .args(argv)
            .output()
            .expect("init failure");
        assert!(!output.status.success(), "argv: {argv:?}");
        assert!(output.stdout.is_empty(), "argv: {argv:?}");
    }
}

/// The Rust binary over the same fixture with the native update driver.
fn repos_rust_native(client: &ReposClient, argv: &[&str]) -> std::process::Output {
    let mut cmd = bin();
    for arg in argv {
        cmd.arg(arg);
    }
    repos_env(&mut cmd, client);
    cmd.env("DOT_BASH", client.scope.path().join("absent-fallback"));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.output().expect("run dot binary")
}

/// A native-update client with an executable sentinel for any unsupported
/// fallback. Native scenarios must never execute it.
struct NativeUpdateFixture {
    client: ReposClient,
    fallback_sentinel: PathBuf,
}

impl NativeUpdateFixture {
    fn stage() -> Self {
        let client = stage_repos_client();
        let fallback_sentinel = client.scope.path().join("unexpected-fallback");
        let fixture = Self {
            client,
            fallback_sentinel,
        };
        fixture.reject_fallback();
        fixture
    }

    /// Install one trusted pre-sync entry point in the fixture's configured
    /// extension root. The native update must relay the hook's stdout and
    /// stderr to its process streams.
    fn with_pre_sync(self, script: &[u8]) -> Self {
        let extensions = self.client.home.join("extensions");
        let hooks = extensions.join("pre-sync.d");
        std::fs::create_dir_all(&hooks).expect("pre-sync directory");
        let hook = hooks.join("10-streams.sh");
        std::fs::write(&hook, script).expect("pre-sync hook");
        std::fs::create_dir_all(self.client.xdg.join("dot")).expect("config directory");
        std::fs::write(
            self.client.xdg.join("dot/config"),
            b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\n",
        )
        .expect("extension config");
        #[cfg(unix)]
        {
            for path in [&extensions, &hooks] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                    .expect("private extension directory");
            }
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700))
                .expect("private pre-sync hook");
        }
        self
    }

    /// Install one trusted merge hook in the configured extension root. The
    /// hook runs through the worker's one-use active-overlay context during
    /// finalization, after the native link pass.
    fn with_merge(self, script: &[u8]) -> Self {
        self.with_merge_files(&[("10-config.sh", script)])
    }

    /// Install an ordered merge-hook fixture. Names are part of the merge
    /// scheduler contract, so callers supply them explicitly for barriers and
    /// deterministic replay cases.
    fn with_merge_files(self, files: &[(&str, &[u8])]) -> Self {
        let extensions = self.client.home.join("extensions");
        let hooks = extensions.join("merge-hooks.d");
        std::fs::create_dir_all(&hooks).expect("merge-hook directory");
        for (name, script) in files {
            std::fs::write(hooks.join(name), script).expect("merge hook");
        }
        std::fs::create_dir_all(self.client.xdg.join("dot")).expect("config directory");
        std::fs::write(
            self.client.xdg.join("dot/config"),
            b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\n",
        )
        .expect("extension config");
        #[cfg(unix)]
        {
            for path in [&extensions, &hooks] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                    .expect("private extension directory");
            }
            for (name, _) in files {
                std::fs::set_permissions(hooks.join(name), std::fs::Permissions::from_mode(0o700))
                    .expect("private merge hook");
            }
        }
        self
    }

    /// Add the smallest profile-aware policy to the otherwise clean native
    /// repository fixture. The existing `alpha` descriptor stays selected in
    /// phase one, so the fallback sentinel distinguishes an unsupported branch
    /// from a missing descriptor or repository error.
    fn with_base_profile(self) -> Self {
        let profiles = self.client.xdg.join("dot/profiles.d");
        std::fs::create_dir_all(&profiles).expect("profile directory");
        std::fs::write(profiles.join("base.conf"), b"version=1\noverlays=alpha\n")
            .expect("base profile");
        std::fs::create_dir_all(self.client.overlay_seed.join("home/.config/profile"))
            .expect("alpha profile tree");
        seed_advance(
            &self.client.overlay_seed,
            "home/.config/profile/value",
            b"alpha\n",
        );
        self
    }

    /// Create two matching selectors that disagree after the base-only pass.
    /// The update must fail natively and preserve the existing generation;
    /// reaching the sentinel instead would mean profiles escaped native execution.
    fn with_conflicting_profile_selectors(self) -> Self {
        let profiles = self.client.xdg.join("dot/profiles.d");
        let root = self.client.xdg.join("dot/profile-selectors.d");
        let local = self.client.xdg.join("dot/profile-selectors.local.d");
        std::fs::create_dir_all(&profiles).expect("profile directory");
        std::fs::create_dir_all(&root).expect("root selector directory");
        std::fs::create_dir_all(&local).expect("local selector directory");
        let user = dot::profiles::current_user().expect("current user");
        std::fs::write(profiles.join("base.conf"), b"version=1\noverlays=alpha\n")
            .expect("base profile");
        std::fs::write(profiles.join("dev.conf"), b"version=1\noverlays=alpha\n")
            .expect("dev profile");
        std::fs::write(
            root.join("base.conf"),
            format!("version=1\nuser={user}\nprofile=base\n"),
        )
        .expect("root selector");
        std::fs::write(
            local.join("dev.conf"),
            format!("version=1\nuser={user}\nprofile=dev\n"),
        )
        .expect("local selector");
        #[cfg(unix)]
        {
            for dir in [&root, &local] {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .expect("private selector directory");
            }
            for file in [root.join("base.conf"), local.join("dev.conf")] {
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))
                    .expect("private selector file");
            }
        }
        self
    }

    /// Stage a base-to-dev profile transition whose alpha hook leaves a
    /// durable marker. The second profile has no selected alpha descriptor,
    /// so a successful native update must retire alpha and remove it from the
    /// lifecycle ledger after linking the new generation.
    fn with_profile_retirement(self) -> Self {
        let profiles = self.client.xdg.join("dot/profiles.d");
        let config = self.client.xdg.join("dot/config");
        let extensions = self.client.home.join("extensions");
        std::fs::create_dir_all(&profiles).expect("profile directory");
        std::fs::create_dir_all(&extensions).expect("extensions directory");
        let support = extensions.join("retirement-support");
        std::fs::write(&support, b"support\n").expect("retirement support file");
        std::fs::write(profiles.join("base.conf"), b"version=1\noverlays=alpha\n")
            .expect("base profile");
        std::fs::write(profiles.join("dev.conf"), b"version=1\noverlays=beta\n")
            .expect("dev profile");
        std::fs::write(
            &config,
            b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndefault_profile=base\n",
        )
        .expect("extension config");
        std::fs::create_dir_all(self.client.overlay_seed.join("dot")).expect("alpha hook dir");
        seed_advance(
            &self.client.overlay_seed,
            "dot/profile-deactivate",
            b"deactivate() { dot_hook_file retirement-support || return; [[ -f $REPLY ]] || return; printf '%s|%s' \"$DOT_RETIRING_OVERLAY\" \"${#OVERLAYS[@]}\" >\"$HOME/alpha-retired\"; }\n",
        );
        let origins = self.client.scope.path().join("origins");
        let (beta_origin, _beta_seed, _branch) = seed_bare_origin(&origins, "beta");
        std::fs::write(
            self.client.xdg.join("dot/overlays.d/20-beta.conf"),
            format!("url=file://{}\n", beta_origin.display()),
        )
        .expect("beta descriptor");
        #[cfg(unix)]
        {
            std::fs::set_permissions(&extensions, std::fs::Permissions::from_mode(0o700))
                .expect("private extension directory");
            std::fs::set_permissions(&support, std::fs::Permissions::from_mode(0o600))
                .expect("private support file");
        }
        self
    }

    /// Publish profile policy only in the next base generation. The process
    /// starts with no policy at its XDG root, so this proves that the native
    /// driver reloads config and discovers an additions-only overlay phase
    /// *after* the base pull rather than relying on startup's stale config.
    fn with_base_discovered_profile_addition(self) -> Self {
        let base_dot = self.client.base_seed.join(".config/dot");
        std::fs::create_dir_all(base_dot.join("profiles.d")).expect("base profiles directory");
        std::fs::create_dir_all(base_dot.join("overlays.d")).expect("base overlays directory");
        std::fs::create_dir_all(self.client.base_seed.join(".config/profile"))
            .expect("base profile tree");
        std::fs::create_dir_all(self.client.base_seed.join("extensions/pre-sync.d"))
            .expect("base pre-sync directory");
        std::fs::create_dir_all(self.client.overlay_seed.join("home/.config/profile"))
            .expect("alpha profile tree");
        std::fs::write(
            self.client.overlay_seed.join("home/.config/profile/value"),
            b"alpha\n",
        )
        .expect("alpha profile value");
        seed_advance(
            &self.client.overlay_seed,
            "home/.config/profile/value",
            b"alpha\n",
        );

        let origins = self.client.scope.path().join("origins");
        let (beta_origin, beta_seed, _branch) = seed_bare_origin(&origins, "beta");
        std::fs::create_dir_all(beta_seed.join("home/.config/profile")).expect("beta profile tree");
        seed_advance(&beta_seed, "home/.config/profile/value", b"beta\n");

        seed_advance(&self.client.base_seed, ".config/profile/value", b"base\n");
        seed_advance(
            &self.client.base_seed,
            ".config/dot/config",
            b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndefault_profile=dev\n",
        );
        seed_advance(
            &self.client.base_seed,
            "extensions/pre-sync.d/10-after-base.sh",
            b"# shellcheck shell=bash\nprepare() { printf '%s' \"$DOT_PRE_SYNC_STAGE\" >\"$HOME/post-base-pre-sync\"; }\n",
        );
        seed_advance(
            &self.client.base_seed,
            ".config/dot/profiles.d/base.conf",
            b"version=1\noverlays=alpha\n",
        );
        seed_advance(
            &self.client.base_seed,
            ".config/dot/profiles.d/dev.conf",
            b"version=1\noverlays=beta\n",
        );
        seed_advance(
            &self.client.base_seed,
            ".config/dot/overlays.d/10-alpha.conf",
            // Deliberately differs from the entry-generation descriptor.
            // The second phase must identify alpha by name, not re-pull it
            // because the refreshed record makes this source optional.
            format!(
                "url=file://{}\noptional=true\n",
                self.client.overlay_origin.display()
            )
            .as_bytes(),
        );
        seed_advance(
            &self.client.base_seed,
            ".config/dot/overlays.d/20-beta.conf",
            format!("url=file://{}\n", beta_origin.display()).as_bytes(),
        );
        self
    }

    /// Publish a base profile that initially selects alpha. A private local
    /// selector agrees with that default; the caller can later publish a
    /// conflicting base selector to verify snapshot restoration after pull.
    fn with_base_profile_rollback(self) -> Self {
        let base_dot = self.client.base_seed.join(".config/dot");
        std::fs::create_dir_all(base_dot.join("profiles.d")).expect("base profiles directory");
        std::fs::create_dir_all(base_dot.join("overlays.d")).expect("base overlays directory");
        std::fs::create_dir_all(self.client.base_seed.join(".config/profile"))
            .expect("base profile tree");
        std::fs::create_dir_all(self.client.overlay_seed.join("home/.config/profile"))
            .expect("alpha profile tree");
        seed_advance(
            &self.client.overlay_seed,
            "home/.config/profile/value",
            b"overlay\n",
        );
        seed_advance(&self.client.base_seed, ".config/profile/value", b"base\n");
        seed_advance(
            &self.client.base_seed,
            ".config/dot/config",
            b"version=1\ndefault_profile=base\n",
        );
        seed_advance(
            &self.client.base_seed,
            ".config/dot/profiles.d/base.conf",
            b"version=1\noverlays=alpha\n",
        );
        seed_advance(
            &self.client.base_seed,
            ".config/dot/profiles.d/dev.conf",
            b"version=1\noverlays=alpha\n",
        );
        seed_advance(
            &self.client.base_seed,
            ".config/dot/overlays.d/10-alpha.conf",
            format!("url=file://{}\n", self.client.overlay_origin.display()).as_bytes(),
        );
        let selectors = self
            .client
            .home
            .join(".config/dot/profile-selectors.local.d");
        std::fs::create_dir_all(&selectors).expect("local selector directory");
        let selector = selectors.join("base.conf");
        let user = dot::profiles::current_user().expect("current user");
        std::fs::write(&selector, format!("version=1\nuser={user}\nprofile=base\n"))
            .expect("local base selector");
        #[cfg(unix)]
        {
            std::fs::set_permissions(&selectors, std::fs::Permissions::from_mode(0o700))
                .expect("private selector directory");
            std::fs::set_permissions(&selector, std::fs::Permissions::from_mode(0o600))
                .expect("private selector file");
        }
        self
    }

    fn reject_fallback(&self) {
        dot_test_support::install_fixture_executable(
            &self.fallback_sentinel,
            b"#!/bin/sh\nprintf 'UNEXPECTED-FALLBACK\n' >&2\nexit 97\n",
            0o755,
        )
        .expect("install fallback sentinel");
    }

    fn rust_dot(&self, argv: &[&str]) -> std::process::Output {
        self.rust_dot_with(argv, |_| {})
    }

    fn rust_dot_with_bash(&self, argv: &[&str]) -> std::process::Output {
        self.rust_dot_with(argv, |command| {
            command.env("DOT_BASH", dot_test_support::bash());
        })
    }

    fn rust_dot_with_bash_and(
        &self,
        argv: &[&str],
        configure: impl FnOnce(&mut Command),
    ) -> std::process::Output {
        self.rust_dot_with(argv, |command| {
            command.env("DOT_BASH", dot_test_support::bash());
            configure(command);
        })
    }

    fn rust_dot_with(
        &self,
        argv: &[&str],
        configure: impl FnOnce(&mut Command),
    ) -> std::process::Output {
        let mut cmd = bin();
        for arg in argv {
            cmd.arg(arg);
        }
        repos_env(&mut cmd, &self.client);
        if self.fallback_sentinel.exists() {
            cmd.env("DOT_BASH", &self.fallback_sentinel);
        }
        configure(&mut cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.output().expect("run native update")
    }

    #[cfg(unix)]
    fn spawn_rust_dot_with_bash(&self, argv: &[&str]) -> std::process::Child {
        self.spawn_rust_dot_with_bash_and(argv, |_| {})
    }

    #[cfg(unix)]
    fn spawn_rust_dot_with_bash_and(
        &self,
        argv: &[&str],
        configure: impl FnOnce(&mut Command),
    ) -> std::process::Child {
        use std::os::unix::process::CommandExt as _;

        let mut cmd = bin();
        cmd.args(argv);
        repos_env(&mut cmd, &self.client);
        cmd.env("DOT_BASH", dot_test_support::bash());
        configure(&mut cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: setsid has no memory arguments and gives failure cleanup an
        // outer session containing Dot plus any child that fails to isolate.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        cmd.spawn().expect("spawn native update")
    }
}

fn assert_native_silent(output: &std::process::Output, label: &str) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{label} status; stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "{label} stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "{label} stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Assert the last cron outcome line under a fixture home names
/// `outcome`/`stage` with a sane epoch stamp; returns every field
/// for detail assertions.
fn assert_cron_outcome(home: &Path, outcome: &str, stage: &str) -> Vec<String> {
    let log = std::fs::read_to_string(home.join(".local/state/dot/update.log"))
        .expect("cron outcome log");
    let line = log.lines().last().expect("outcome line").to_string();
    let fields: Vec<&str> = line.split_whitespace().collect();
    assert!(fields.len() >= 3, "outcome fields: {line}");
    let epoch: i64 = fields[0].parse().expect("outcome epoch");
    assert!(epoch > 1_700_000_000, "outcome epoch sane: {line}");
    assert_eq!(fields[1], outcome, "outcome kind: {line}");
    assert_eq!(fields[2], stage, "outcome stage: {line}");
    fields.into_iter().map(str::to_string).collect()
}

#[cfg(unix)]
fn arm_base_stat_sentinel(client: &ReposClient) -> std::io::Result<std::process::Output> {
    let tracked = client.home.join("tracked.txt");
    let modified = std::fs::metadata(&tracked)?.modified()?;
    std::fs::File::options()
        .write(true)
        .open(&tracked)?
        .set_modified(modified + Duration::from_secs(2))?;
    repos_git_prefix_output(
        &client.base_git_dir,
        &client.home,
        &["diff-files", "--name-only", "--", "tracked.txt"],
    )
}

/// Observe a real update at a hook boundary, interrupt it, and reap it before
/// making assertions. Keeping assertions after the reap prevents a failed
/// readiness or stat-cache precondition from leaking the blocked fixture.
#[cfg(unix)]
struct CancelledUpdate<T> {
    ready: bool,
    observed: Option<T>,
    worker_identity_valid: bool,
    worker_in_dot_foreground_group: bool,
    signal_result: i32,
    exited: bool,
    worker_gone: bool,
    output: std::process::Output,
}

/// Render a reaped child's streams for exit-code assertions. A
/// signal-death mismatch without the child's output (notably a
/// `DOT_TEARDOWN_FAIL` line) is unactionable under load. Takes the
/// output by reference because several callers already moved the
/// observation out of the [`CancelledUpdate`].
#[cfg(unix)]
fn cancelled_output_detail(output: &std::process::Output) -> String {
    format!(
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[cfg(unix)]
#[derive(Clone, Debug, Eq, PartialEq)]
struct TestProcessIdentity {
    pid: i32,
    pgid: i32,
    sid: i32,
    generation: Vec<u8>,
}

#[cfg(unix)]
struct PinnedTestProcess {
    identity: TestProcessIdentity,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pidfd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl PinnedTestProcess {
    fn claim(identity: TestProcessIdentity) -> Option<Self> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::fd::FromRawFd as _;

            // SAFETY: pidfd_open only observes the positive fixture PID.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, identity.pid, 0) };
            if fd < 0 {
                return None;
            }
            // SAFETY: a successful pidfd_open returns one newly owned fd.
            let pidfd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) };
            if !same_test_process(&identity) {
                return None;
            }
            Some(Self { identity, pidfd })
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            same_test_process(&identity).then_some(Self { identity })
        }
    }

    fn signal_for_cleanup(&self, signal: i32) -> bool {
        if !same_test_process(&self.identity) {
            return false;
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::fd::AsRawFd as _;

            if self.identity.pid == self.identity.pgid
                && self.identity.pid == self.identity.sid
                && self.identity.pgid != unsafe { libc::getpgrp() }
            {
                // The retained pidfd keeps this process-group number from
                // being recycled between the generation check and delivery.
                // SAFETY: the pinned fixture leader anchors this private group.
                let group_result = unsafe { libc::kill(-self.identity.pgid, signal) };
                if group_result == 0 {
                    return true;
                }
            }
            // SAFETY: pidfd_send_signal addresses the retained kernel process
            // identity, never a subsequently reused numeric PID.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.pidfd.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                ) == 0
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            // No portable stable handle exists for a non-child fixture. Its
            // scripts are self-bounded on these platforms; fail closed rather
            // than signaling a cached numeric PID.
            let _ = signal;
            false
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn test_process_generation(pid: i32) -> Option<Vec<u8>> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let end = stat.windows(2).rposition(|part| part == b") ")?;
    stat[end + 2..]
        .split(|byte| byte.is_ascii_whitespace())
        .nth(19)
        .map(<[u8]>::to_vec)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn test_process_generation(pid: i32) -> Option<Vec<u8>> {
    let output = Command::new("/bin/ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let generation = output.status.success().then_some(output.stdout)?;
    (!generation.iter().all(u8::is_ascii_whitespace)).then_some(generation)
}

#[cfg(unix)]
fn test_process_identity(pid: i32) -> Option<TestProcessIdentity> {
    let generation = test_process_generation(pid)?;
    // SAFETY: pid is positive and these calls only query process topology.
    let (pgid, sid) = unsafe { (libc::getpgid(pid), libc::getsid(pid)) };
    let identity = TestProcessIdentity {
        pid,
        pgid,
        sid,
        generation,
    };
    (pgid > 0 && sid > 0 && test_process_generation(pid)? == identity.generation)
        .then_some(identity)
}

#[cfg(unix)]
fn same_test_process(identity: &TestProcessIdentity) -> bool {
    test_process_identity(identity.pid).as_ref() == Some(identity)
}

#[cfg(unix)]
struct TestChildGuard {
    child: Option<std::process::Child>,
    marker: PathBuf,
    worker: Option<PinnedTestProcess>,
}

#[cfg(unix)]
impl TestChildGuard {
    fn new(child: std::process::Child, marker: &Path) -> Self {
        Self {
            child: Some(child),
            marker: marker.to_path_buf(),
            worker: None,
        }
    }

    fn child(&mut self) -> &mut std::process::Child {
        self.child.as_mut().expect("owned test child")
    }

    fn read_worker(&self) -> Option<PinnedTestProcess> {
        let pid = std::fs::read_to_string(&self.marker)
            .ok()?
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|pid| *pid > 0)?;
        PinnedTestProcess::claim(test_process_identity(pid)?)
    }

    fn observe_worker(&mut self) -> Option<TestProcessIdentity> {
        let worker = self.read_worker()?;
        let identity = worker.identity.clone();
        self.worker = Some(worker);
        Some(identity)
    }

    fn force_stop_dot(&mut self) {
        // `Child::kill` addresses the retained child identity. Any marked
        // subprocess is separately pinned before cleanup; never infer group
        // authority from Dot's numeric PID on a failing assertion path.
        let _ = self.child().kill();
    }

    fn exited_wnowait(&self) -> std::io::Result<bool> {
        let child = self.child.as_ref().expect("owned test child");
        // SAFETY: waitid writes only the initialized local siginfo and WNOWAIT
        // retains the leader until fixture descendants have been checked.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(info.si_pid() != 0)
        }
    }

    fn wait_with_output(&mut self) -> std::io::Result<std::process::Output> {
        self.child
            .take()
            .expect("owned test child")
            .wait_with_output()
    }

    fn cleanup_worker(&mut self) {
        if self.worker.is_none() {
            self.worker = self.read_worker();
        }
        let Some(worker) = &self.worker else {
            return;
        };
        let _ = worker.signal_for_cleanup(libc::SIGKILL);
    }
}

#[cfg(unix)]
impl Drop for TestChildGuard {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.force_stop_dot();
        }
        self.cleanup_worker();
        if self.child.is_some() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !self.exited_wnowait().unwrap_or(false) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if self.exited_wnowait().unwrap_or(false) {
                let _ = self.child().wait();
            }
            self.child.take();
        }
    }
}

#[cfg(unix)]
fn cancel_after_marker<T>(
    child: std::process::Child,
    marker: &Path,
    observe: impl FnOnce() -> T,
) -> CancelledUpdate<T> {
    cancel_after_marker_with_signal(child, marker, libc::SIGTERM, observe)
}

#[cfg(unix)]
const HANDLED_SIGNAL_CASES: [(i32, i32, &str); 4] = [
    (libc::SIGHUP, 129, "hup"),
    (libc::SIGINT, 130, "int"),
    (libc::SIGQUIT, 131, "quit"),
    (libc::SIGTERM, 143, "term"),
];

// The TERM-ignoring fixtures that block under this helper idle in 50 ms
// steps for at most 6000 iterations: at least 300s, and longer under load,
// against a worst case here of about 80s (60s readiness, 10s exit, then 5s
// worker exit plus cleanup). A teardown regression still fails the test,
// but a fixture nothing reaped exits on its own instead of looping forever.
#[cfg(unix)]
fn cancel_after_marker_with_signal<T>(
    child: std::process::Child,
    marker: &Path,
    signal: i32,
    observe: impl FnOnce() -> T,
) -> CancelledUpdate<T> {
    let mut child = TestChildGuard::new(child, marker);
    let ready = wait_for_child_marker(&mut child, marker);
    let worker = ready.then(|| child.observe_worker()).flatten();
    let worker_identity_valid = worker
        .as_ref()
        .is_some_and(|identity| identity.sid == identity.pid && identity.pgid == identity.pid);
    let dot_pid = child.child().id() as i32;
    // SAFETY: both positive PIDs are retained by the fixture at this point;
    // getpgid/getsid only observe their current terminal topology.
    let dot_group = unsafe { libc::getpgid(dot_pid) };
    let dot_session = unsafe { libc::getsid(dot_pid) };
    let worker_in_dot_foreground_group = worker
        .as_ref()
        .is_some_and(|worker| worker.pgid == dot_group && worker.sid == dot_session);
    let observed = ready.then(observe);
    // SAFETY: this fixture owns the positive Dot child and the caller supplies
    // one of the four signals handled by the CLI owner.
    let signal_result = unsafe { libc::kill(child.child().id() as i32, signal) };
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut exited = false;
    while Instant::now() < deadline {
        if child.exited_wnowait().unwrap_or(false) {
            exited = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if !exited {
        child.force_stop_dot();
    }
    let worker_gone = worker.as_ref().is_some_and(wait_for_process_exit);
    if !worker_gone {
        child.cleanup_worker();
        if let Some(identity) = &worker {
            let _ = wait_for_process_exit(identity);
        }
    }
    let output = child.wait_with_output().expect("reap interrupted update");
    CancelledUpdate {
        ready,
        observed,
        worker_identity_valid,
        worker_in_dot_foreground_group,
        signal_result,
        exited,
        worker_gone,
        output,
    }
}

#[cfg(unix)]
fn wait_for_process_exit(identity: &TestProcessIdentity) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !same_test_process(identity) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    !same_test_process(identity)
}

#[cfg(unix)]
#[test]
fn cli_fixture_rejects_a_stale_process_generation() {
    let current =
        test_process_identity(std::process::id() as i32).expect("current process identity");
    let mut stale = current.clone();
    stale.generation.push(b'x');

    assert!(same_test_process(&current));
    assert!(!same_test_process(&stale));
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn cli_cleanup_guard_suppresses_delivery_after_generation_change() {
    use std::os::unix::process::CommandExt as _;

    let mut command = Command::new("sleep");
    command.arg("30").stdin(Stdio::null());
    // SAFETY: setsid has no memory arguments and creates a private fixture
    // process group before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = command.spawn().expect("spawn cleanup guard fixture");
    let identity = test_process_identity(child.id() as i32).expect("fixture identity");
    let mut pinned = PinnedTestProcess::claim(identity).expect("pin fixture identity");
    pinned.identity.generation.push(b'x');

    assert!(!pinned.signal_for_cleanup(libc::SIGKILL));
    assert_eq!(child.try_wait().expect("observe fixture"), None);
    child.kill().expect("stop retained fixture child");
    child.wait().expect("reap retained fixture child");
}

#[test]
fn update_native_entry_edges_reject_fallback() {
    // Each row installs the unsupported-fallback sentinel, so success proves
    // the native entry handled the edge.
    let clean = NativeUpdateFixture::stage();
    clean.reject_fallback();
    assert_native_silent(&clean.rust_dot(&["update", "--cron"]), "clean cron");

    let mtime = NativeUpdateFixture::stage();
    let tracked = mtime.client.home.join("tracked.txt");
    let modified = std::fs::metadata(&tracked)
        .expect("stat tracked file")
        .modified()
        .expect("tracked mtime");
    std::fs::File::options()
        .write(true)
        .open(&tracked)
        .expect("open tracked file")
        .set_modified(modified + Duration::from_secs(2))
        .expect("bump tracked mtime");
    mtime.reject_fallback();
    assert_native_silent(&mtime.rust_dot(&["update", "--cron"]), "mtime cron");
    #[cfg(unix)]
    {
        let normalized = repos_git_prefix_output(
            &mtime.client.base_git_dir,
            &mtime.client.home,
            &["diff-files", "--name-only", "--", "tracked.txt"],
        )
        .expect("inspect normalized mtime");
        assert!(
            normalized.status.success(),
            "inspect normalized mtime: {}",
            String::from_utf8_lossy(&normalized.stderr)
        );
        assert_eq!(
            normalized.stdout, b"",
            "successful cleanup refreshes the base index stat cache"
        );
    }

    let unresolved = NativeUpdateFixture::stage();
    std::fs::write(unresolved.client.home.join("tracked.txt"), b"local edit\n")
        .expect("make unresolved edit");
    unresolved.reject_fallback();
    // Handoff finding #1 deliberately ends cron dirty-skip silence
    // (verified against `src/update_engine.rs::run_gathered`): the
    // exit stays 0 and the edit is untouched, but the run now warns
    // on stderr and records the skip in the outcome log.
    let skipped = unresolved.rust_dot(&["update", "--cron"]);
    assert_eq!(
        skipped.status.code(),
        Some(0),
        "unresolved cron status; stdout={} stderr={}",
        String::from_utf8_lossy(&skipped.stdout),
        String::from_utf8_lossy(&skipped.stderr)
    );
    assert!(skipped.stdout.is_empty(), "unresolved cron stdout");
    assert!(
        String::from_utf8_lossy(&skipped.stderr)
            .contains("cron update skipped with unresolved local edits (tracked.txt)"),
        "unresolved cron warns: {}",
        String::from_utf8_lossy(&skipped.stderr)
    );
    let skip = assert_cron_outcome(&unresolved.client.home, "skip", "dirty");
    assert!(
        skip.iter().any(|field| field == "tracked.txt"),
        "skip names the dirty file: {skip:?}"
    );
    // The any-trigger last-run stamp records the skip too, so doctor never
    // mistakes a skipping cron for one that never ran.
    let last_run = std::fs::read_to_string(
        unresolved
            .client
            .home
            .join(".local/state/dot/update.last-run"),
    )
    .expect("last run");
    assert!(last_run.ends_with(" skip cron\n"), "{last_run:?}");
    // The cause record repeats that header and names the edited file, so
    // doctor can say what blocks cron without parsing the outcome log.
    let state = unresolved.client.home.join(".local/state");
    let failure = dot::update_status::read_last_failure(&state).expect("skip cause");
    assert!(
        failure.describes(&dot::update_status::read_last_run(&state).expect("last run")),
        "{failure:?}"
    );
    let edited: Vec<(&str, &str)> = failure
        .items
        .iter()
        .map(|item| (item.stage.as_str(), item.name.as_str()))
        .collect();
    assert_eq!(edited, [("dirty", "tracked.txt")]);
    assert_eq!(
        std::fs::read(unresolved.client.home.join("tracked.txt")).expect("read unresolved edit"),
        b"local edit\n",
        "cron must leave a real local edit alone",
    );

    let force = NativeUpdateFixture::stage();
    force.reject_fallback();
    assert_native_silent(
        &force.rust_dot(&["update", "--quiet", "--force"]),
        "force with provider none",
    );

    let frozen = NativeUpdateFixture::stage();
    frozen.reject_fallback();
    assert_native_silent(
        &frozen.rust_dot_with(&["update", "--quiet"], |cmd| {
            cmd.env("DOT_OVERLAY_LINKS_FROZEN", "1");
        }),
        "stale frozen marker",
    );
}

#[test]
fn cron_outcome_log_records_ok_and_fail_with_success_stamp() {
    // Handoff finding #6: every cron run appends one outcome record,
    // and finding #1's doctor check reads the success stamp below.
    let clean = NativeUpdateFixture::stage();
    clean.reject_fallback();
    assert_native_silent(
        &clean.rust_dot(&["update", "--cron"]),
        "clean cron records ok",
    );
    assert_cron_outcome(&clean.client.home, "ok", "update");
    let stamp = std::fs::read_to_string(
        clean
            .client
            .home
            .join(".local/state/dot/update.last-success"),
    )
    .expect("success stamp");
    let stamped: i64 = stamp.trim().parse().expect("stamp epoch");
    assert!(stamped > 1_700_000_000, "stamp epoch sane: {stamp}");
    // A clean run also stamps convergence, with no failing stages.
    let converged = std::fs::read_to_string(
        clean
            .client
            .home
            .join(".local/state/dot/update.last-converged"),
    )
    .expect("convergence stamp");
    assert_eq!(converged, stamp, "clean convergence names no stage");

    // A failing merge hook fails the run, records `fail`, and leaves
    // no success stamp behind.
    let failing = NativeUpdateFixture::stage().with_merge(b"merge() { return 3; }\n");
    let output = failing.rust_dot_with_bash(&["update", "--cron"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "failing cron status; stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_cron_outcome(&failing.client.home, "fail", "update");
    assert!(
        !failing
            .client
            .home
            .join(".local/state/dot/update.last-success")
            .exists(),
        "failed cron run writes no success stamp"
    );
    // A failed merge hook means configs did not converge: a real failure,
    // never the degraded outcome, so no convergence stamp either.
    assert!(
        !failing
            .client
            .home
            .join(".local/state/dot/update.last-converged")
            .exists(),
        "failed merge hook is not converged"
    );

    // Plain updates stay out of the cron log: the history-tree tests
    // pin the state directory across non-cron runs.
    let plain = NativeUpdateFixture::stage();
    plain.reject_fallback();
    assert_native_silent(
        &plain.rust_dot(&["update", "--quiet"]),
        "plain update stays silent",
    );
    assert!(
        !plain
            .client
            .home
            .join(".local/state/dot/update.log")
            .exists(),
        "non-cron runs write no outcome record"
    );
}

#[test]
fn update_native_invalid_home_rejects_fallback() {
    for (label, home, state) in [
        ("missing absolute state", None, Some("state")),
        (
            "relative absolute state",
            Some("relative-home"),
            Some("state"),
        ),
        ("missing absent state", None, None),
        ("relative absent state", Some("relative-home"), None),
    ] {
        let fixture = NativeUpdateFixture::stage();
        let state_path = fixture.client.scope.path().join("invalid-home-state");
        fixture.reject_fallback();
        let output = fixture.rust_dot_with(&["update", "--quiet"], |cmd| {
            match home {
                Some(home) => {
                    cmd.env("HOME", home);
                }
                None => {
                    cmd.env_remove("HOME");
                }
            }
            // Keep startup's config lookup independently resolvable. The
            // update entry itself, not config loading, owns this error row.
            cmd.env("XDG_CONFIG_HOME", &fixture.client.xdg);
            match state {
                Some(_) => {
                    cmd.env("XDG_STATE_HOME", &state_path);
                }
                None => {
                    cmd.env_remove("XDG_STATE_HOME");
                }
            }
        });
        assert_eq!(output.status.code(), Some(1), "{label} status");
        assert!(output.stdout.is_empty(), "{label} stdout");
        assert!(output.stderr.is_empty(), "{label} stderr");
    }
}

#[test]
fn update_native_configured_pre_sync_hook_uses_the_hardened_worker() {
    // A configured hook must run only after the native worker has validated
    // its one-use context. The marker proves the hook actually ran.
    let fixture = NativeUpdateFixture::stage();
    let extensions = fixture.client.home.join("extensions/pre-sync.d");
    std::fs::create_dir_all(&extensions).expect("pre-sync directory");
    let hook = extensions.join("10-hook.sh");
    std::fs::write(
        &hook,
        b"prepare() { printf prepared >\"$HOME/pre-sync-ran\"; }\n",
    )
    .expect("pre-sync hook");
    std::fs::create_dir_all(fixture.client.xdg.join("dot")).expect("config directory");
    std::fs::write(
        fixture.client.xdg.join("dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\n",
    )
    .expect("extension config");
    #[cfg(unix)]
    {
        std::fs::set_permissions(
            fixture.client.home.join("extensions"),
            std::fs::Permissions::from_mode(0o700),
        )
        .expect("private extension root");
        std::fs::set_permissions(&extensions, std::fs::Permissions::from_mode(0o700))
            .expect("private pre-sync directory");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700))
            .expect("executable pre-sync hook");
    }
    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_native_silent(&output, "configured pre-sync hook");
    assert_eq!(
        std::fs::read(fixture.client.home.join("pre-sync-ran")).expect("pre-sync marker"),
        b"prepared"
    );
}

#[test]
fn update_native_pre_sync_reports_invalid_explicit_bash_once() {
    let fixture = NativeUpdateFixture::stage()
        .with_pre_sync(b"prepare() { printf prepared >\"$HOME/pre-sync-ran\"; }\n");
    let output = fixture.rust_dot(&["update", "--quiet"]);
    let expected = format!(
        "checkout Bash resolver: explicit interpreter is not Bash 4 or newer: {}\n",
        fixture.fallback_sentinel.display()
    );

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(has_bytes(&output.stderr, expected.as_bytes()));
    assert_eq!(
        output
            .stderr
            .windows(expected.len())
            .filter(|window| *window == expected.as_bytes())
            .count(),
        1,
        "resolver failure must be emitted once per operation"
    );
    assert!(has_bytes(
        &output.stderr,
        b"warning: pre-sync extension failed: 10-streams.sh\n"
    ));
    assert!(!fixture.client.home.join("pre-sync-ran").exists());
}

#[test]
fn update_hook_runs_with_only_public_hook_assets() {
    fn copy_tree(source: &Path, destination: &Path) {
        std::fs::create_dir_all(destination).expect("copy destination");
        for entry in std::fs::read_dir(source).expect("copy source") {
            let entry = entry.expect("source entry");
            let target = destination.join(entry.file_name());
            if entry.file_type().expect("source type").is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).expect("copy public asset");
            }
        }
    }

    let fixture = NativeUpdateFixture::stage().with_pre_sync(
        b"prepare() { [[ $# -eq 0 ]] || return 91; if command -v ps >/dev/null; then command_line=$(ps -o command= -p $$) || return; [[ $command_line != *file://* ]] || return 92; fi; ! declare -F _ensure_repo_config >/dev/null || return 93; ! declare -F _overlay_record_link_target >/dev/null || return 94; for helper in _overlay_link_target _overlay_private_regular_file _overlay_parse_manifest_record _overlay_manifest_safe _overlay_is_worktree _overlay_effective_url _overlay_origin_matches _overlay_checkout_matches; do declare -F \"$helper\" >/dev/null || return 95; done; printf prepared >\"$HOME/pre-sync-ran\"; }\n",
    );
    let release_root = fixture.client.home.join("native-release");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("lib/dot/public"),
        &release_root.join("lib/dot/public"),
    );
    std::fs::write(release_root.join(".dot-install.json"), b"{}\n").expect("release metadata");

    let output = fixture.rust_dot_with_bash_and(&["update", "--quiet"], |command| {
        command.env("DOT_SOURCE_ROOT", &release_root);
    });
    assert_native_silent(&output, "release-only pre-sync hook");
    assert_eq!(
        std::fs::read(fixture.client.home.join("pre-sync-ran")).expect("pre-sync marker"),
        b"prepared"
    );
}

#[test]
fn update_native_pre_sync_success_relays_both_streams() {
    let fixture = NativeUpdateFixture::stage().with_pre_sync(
        b"prepare() { printf 'pre-sync stdout\\n'; printf 'pre-sync stderr\\n' >&2; }\n",
    );
    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(has_bytes(&output.stdout, b"pre-sync stdout\n"));
    assert!(has_bytes(&output.stderr, b"pre-sync stderr\n"));
}

#[test]
fn update_native_pre_sync_failure_relays_both_streams() {
    let fixture = NativeUpdateFixture::stage().with_pre_sync(
        b"prepare() { printf 'pre-sync stdout\\n'; printf 'pre-sync stderr\\n' >&2; return 7; }\n",
    );
    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(has_bytes(&output.stdout, b"pre-sync stdout\n"));
    assert!(has_bytes(&output.stderr, b"pre-sync stderr\n"));
}

#[test]
fn update_observes_overlay_checkout_removed_by_pre_sync_hook() {
    // Discovery memoizes the overlay as a live worktree before hooks
    // run; a pre-sync hook that deletes `.git` must be observed by
    // the pull phase, not masked by the stale memoized answer.
    let fixture = NativeUpdateFixture::stage()
        .with_pre_sync(b"prepare() { rm -rf \"$HOME/.dotfiles-alpha/.git\"; }\n");
    let output = fixture.rust_dot_with_bash(&["update"]);
    assert!(has_bytes(&output.stdout, b"not a Git worktree"));
}

#[test]
fn update_native_merge_hook_runs_with_a_large_job_limit() {
    let fixture = NativeUpdateFixture::stage()
        .with_merge(b"merge() { printf merged >\"$HOME/merge-hook-ran\"; }\n");
    let output = fixture.rust_dot_with_bash_and(&["update", "--quiet"], |cmd| {
        cmd.env("DOT_MERGE_JOBS", "1000000000");
    });
    assert_native_silent(&output, "merge-hook success");
    assert_eq!(
        std::fs::read(fixture.client.home.join("merge-hook-ran")).expect("merge marker"),
        b"merged",
        "merge hook ran"
    );
}

#[test]
fn update_native_verbose_merge_replays_hook_output_in_declaration_order() {
    // A missing stage update or replay would make the quiet happy-path pass
    // while losing the human-visible hook result contract. Alpha waits for
    // beta and beta for gamma, which only starts once alpha frees one of the
    // two workers, so the cross-hook waits are bounded by a 300s wall-clock
    // deadline: still finite, and never the check itself (the ordering
    // assertions below are). The bound is wall clock, not iterations:
    // each poll forks `sleep`, so under load an iteration costs far more
    // than 10ms and an iteration count is not a time bound at all. The
    // 300s is provisional, not a claimed root cause: the failing
    // scheduled run's effective iteration bound was ~150s (3000 polls at
    // ~50ms under load), so 300s is 2x that worst case pending diagnostic
    // evidence from a recurrence. The investigation stays open, and the
    // timeout lines below name the awaited marker.
    let hooks: &[(&str, &[u8])] = &[
        (
            "10-alpha.sh",
            b"merge() { deadline=$((SECONDS + 300)); while [[ ! -e $HOME/beta-ready ]]; do (( SECONDS < deadline )) || { printf 'timed out waiting for beta-ready after 300s\\n'; return 9; }; sleep 0.01; done; printf 'Alpha result\\nalpha detail\\n'; printf alpha >\"$HOME/alpha-done\"; }\n",
        ),
        (
            "11-beta.sh",
            b"merge() { printf ready >\"$HOME/beta-ready\"; deadline=$((SECONDS + 300)); while [[ ! -e $HOME/gamma-ready ]]; do (( SECONDS < deadline )) || { printf 'timed out waiting for gamma-ready after 300s\\n'; return 9; }; sleep 0.01; done; printf 'Beta result\\nbeta detail\\n'; printf beta >\"$HOME/beta-done\"; }\n",
        ),
        (
            "12-gamma.sh",
            b"merge() { printf ready >\"$HOME/gamma-ready\"; printf 'Gamma result\\ngamma detail\\n'; printf gamma >\"$HOME/gamma-done\"; }\n",
        ),
        (
            "20-barrier.serial.sh",
            b"merge() { [[ $(<\"$HOME/alpha-done\") == alpha && $(<\"$HOME/beta-done\") == beta && $(<\"$HOME/gamma-done\") == gamma ]] || return 9; printf 'Barrier result\\n'; printf barrier >\"$HOME/barrier-done\"; }\n",
        ),
        (
            "30-delta.sh",
            b"merge() { [[ $(<\"$HOME/barrier-done\") == barrier ]] || return 9; printf 'Delta result\\n'; printf delta >\"$HOME/delta-done\"; }\n",
        ),
    ];
    let fixture = NativeUpdateFixture::stage().with_merge_files(hooks);
    let output = fixture.rust_dot_with_bash_and(&["update", "--verbose"], |cmd| {
        // Force a two-worker batch even on a one-core runner. The serial hook
        // proves the whole batch joined before its barrier starts.
        cmd.env("DOT_UPDATE_JOBS", "1");
        cmd.env("DOT_MERGE_JOBS", "2");
    });
    assert_eq!(
        output.status.code(),
        Some(0),
        "update status; stdout={} stderr={} markers={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        [
            "beta-ready",
            "alpha-done",
            "beta-done",
            "gamma-ready",
            "barrier-done",
            "delta-done",
        ]
        .map(|name| (name, fixture.client.home.join(name).exists())),
    );
    assert_eq!(
        output.stderr,
        b"",
        "update stderr; stdout={}",
        String::from_utf8_lossy(&output.stdout)
    );
    let positions = [
        b"Alpha result".as_slice(),
        b"Beta result".as_slice(),
        b"Gamma result".as_slice(),
        b"Barrier result".as_slice(),
        b"Delta result".as_slice(),
    ]
    .map(|expected| {
        output
            .stdout
            .windows(expected.len())
            .position(|window| window == expected)
            .expect("literal merge output")
    });
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "parallel captures replay in declaration order before and after the serial barrier: {:?}",
        output.stdout
    );
    for detail in [
        b"\n    alpha detail\n".as_slice(),
        b"\n    beta detail\n".as_slice(),
        b"\n    gamma detail\n".as_slice(),
    ] {
        assert!(has_bytes(&output.stdout, detail));
    }
    for (name, expected) in [
        ("alpha-done", b"alpha".as_slice()),
        ("beta-done", b"beta".as_slice()),
        ("gamma-done", b"gamma".as_slice()),
        ("barrier-done", b"barrier".as_slice()),
        ("delta-done", b"delta".as_slice()),
    ] {
        assert_eq!(
            std::fs::read(fixture.client.home.join(name)).expect("merge marker"),
            expected,
            "{name}"
        );
    }
}

#[test]
fn update_native_verbose_merge_preserves_non_utf8_output() {
    let script = b"merge() { printf 'Binary '; printf '\\377'; printf 'A\\0B\\n'; }\n";
    let fixture = NativeUpdateFixture::stage().with_merge(script);
    let output = fixture.rust_dot_with_bash(&["update", "--verbose"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stderr, b"");
    assert!(
        output.stdout.contains(&0xff),
        "native replay preserves the non-UTF-8 byte"
    );
    assert!(
        !output.stdout.contains(&0),
        "the public hook boundary discards NUL bytes while parsing output"
    );
    assert!(has_bytes(&output.stdout, b"Binary \xffAB"));
}

#[test]
fn update_native_merge_without_an_entry_point_fails() {
    // A helper-looking `*.sh` is discovered, but the worker writes a zero
    // merge record and exits nonzero. It must still fail the aggregate stage.
    let fixture = NativeUpdateFixture::stage().with_merge(b"helper() { :; }\n");
    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"");
    assert_eq!(output.stderr, b"");
}

#[test]
fn update_native_unsafe_merge_hook_is_rejected() {
    // Discovery rejects an unsafe entry point before invoking it.
    let fixture = NativeUpdateFixture::stage().with_merge(b"merge() { :; }\n");
    std::fs::set_permissions(
        fixture
            .client
            .home
            .join("extensions/merge-hooks.d/10-config.sh"),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    let output = fixture.rust_dot(&["update", "--quiet"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"");
    assert!(has_bytes(&output.stderr, b"unsafe merge hook"));
}

#[test]
fn update_native_failed_merge_hook_reports_its_capture() {
    // Failed hooks retain their ordered capture for a non-verbose update and
    // still make the aggregate Configs stage fail.
    let script = b"merge() { printf 'merge stdout\\n'; printf 'merge stderr\\n' >&2; return 7; }\n";
    let fixture = NativeUpdateFixture::stage().with_merge(script);
    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"");
    assert!(has_bytes(&output.stderr, b"10-config output:"));
    assert!(has_bytes(&output.stderr, b"merge stdout\n"));
    assert!(has_bytes(&output.stderr, b"merge stderr\n"));
    assert!(has_bytes(
        &output.stderr,
        b"merge stderr\n    exited with status 7; last command: return 7\n"
    ));
}

#[test]
fn update_native_merge_reports_invalid_explicit_bash() {
    let fixture = NativeUpdateFixture::stage().with_merge_files(&[
        (
            "10-first.sh",
            b"merge() { printf first >\"$HOME/merge-first-ran\"; }\n",
        ),
        (
            "20-second.sh",
            b"merge() { printf second >\"$HOME/merge-second-ran\"; }\n",
        ),
    ]);
    let output = fixture.rust_dot(&["update", "--quiet"]);
    let expected = format!(
        "checkout Bash resolver: explicit interpreter is not Bash 4 or newer: {}\n",
        fixture.fallback_sentinel.display()
    );

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        has_bytes(&output.stderr, expected.as_bytes()),
        "merge resolver stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output
            .stderr
            .windows(expected.len())
            .filter(|window| *window == expected.as_bytes())
            .count(),
        1,
        "resolver failure must be emitted once per operation"
    );
    assert!(!fixture.client.home.join("merge-first-ran").exists());
    assert!(!fixture.client.home.join("merge-second-ran").exists());
}

#[test]
fn update_native_merge_hook_receives_active_overlay_context() {
    // The hook observes the one-use active-overlay context inside the public
    // worker boundary.
    let script = b"merge() {\n  [[ $REPLY_SET_KIND == active && $REPLY_STAGE == none && ${#OVERLAYS[@]} -eq 1 && ${OVERLAYS[0]} == alpha\\|* ]] || return 8\n  printf '%s:%s:%s' \"$REPLY_SET_KIND\" \"$REPLY_STAGE\" \"${OVERLAYS[0]%%|*}\" >\"$HOME/merge-context\"\n}\n";
    let fixture = NativeUpdateFixture::stage().with_merge(script);
    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_native_silent(&output, "merge context");
    assert_eq!(
        std::fs::read(fixture.client.home.join("merge-context")).expect("merge context"),
        b"active:none:alpha"
    );
}

#[test]
fn update_native_merge_hook_receives_overlay_manifest() {
    let script = b"merge() { [[ -n ${DOT_OVERLAY_MANIFEST:-} ]] || return 8; printf '%s' \"$DOT_OVERLAY_MANIFEST\" >\"$HOME/merge-manifest\"; }\n";
    let fixture = NativeUpdateFixture::stage().with_merge(script);
    let manifest = fixture.client.home.join("selected-overlay-links");
    let output = fixture.rust_dot_with_bash_and(&["update", "--quiet"], |cmd| {
        cmd.env("DOT_OVERLAY_MANIFEST", &manifest);
    });
    assert_native_silent(&output, "merge manifest");
    assert_eq!(
        std::fs::read_to_string(fixture.client.home.join("merge-manifest")).unwrap(),
        manifest.to_string_lossy()
    );
}

#[test]
fn update_native_merge_hook_logging_defaults_to_not_quiet() {
    let fixture = NativeUpdateFixture::stage().with_merge(
        b"merge() { [[ ${DOT_VERBOSE:-} == 1 && ${SHDEPS_LOG_LEVEL:-} == 2 ]] || return 8; _log hook-log; }\n",
    );
    let output = fixture.rust_dot_with_bash(&["update", "--verbose"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(has_bytes(&output.stdout, b"hook-log"));
    assert_eq!(output.stderr, b"");
}

#[test]
fn update_native_merge_hook_receives_quiet_flag() {
    let fixture = NativeUpdateFixture::stage()
        .with_merge(b"merge() { [[ ${DOT_QUIET:-} == 1 && ${SHDEPS_QUIET:-} == 1 ]]; }\n");
    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_native_silent(&output, "merge quiet flag");
}

#[test]
fn update_native_merge_hook_receives_force_flags() {
    let fixture = NativeUpdateFixture::stage()
        .with_merge(b"merge() { [[ ${DOT_FORCE:-} == 1 && -z ${SHDEPS_FORCE:-} ]]; }\n");
    let output = fixture.rust_dot_with_bash(&["update", "--force", "--quiet"]);
    assert_native_silent(&output, "merge force flags");
}

#[test]
fn update_native_merge_hook_receives_update_lock_token() {
    let fixture = NativeUpdateFixture::stage()
        .with_merge(b"merge() { [[ -n ${DOT_UPDATE_LOCK_TOKEN:-} ]]; }\n");
    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_native_silent(&output, "merge update lock token");
}

#[cfg(unix)]
#[test]
fn direct_signal_during_git_sync_stops_the_owned_command_and_later_stages() {
    let fixture = NativeUpdateFixture::stage()
        .with_merge(b"merge() { : >\"$HOME/merge-after-git-cancel\"; }\n");
    seed_advance(&fixture.client.base_seed, "tracked.txt", b"v2\n");
    let shim_dir = fixture.client.scope.path().join("blocking-git-bin");
    std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
    let marker = fixture.client.home.join("git-sync-ready");
    let git_shim = shim_dir.join("git");
    dot_test_support::install_fixture_executable(
        &git_shim,
        br#"#!/bin/sh
case " $* " in
  *" rebase --no-autostash "*)
    trap '' TERM
    printf '%s\n' "$$" >"$DOT_TEST_GIT_SYNC_READY"
    i=0; while [ "$i" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; exit 1
    ;;
esac
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
        0o755,
    )
    .expect("install Git shim");
    let mut paths = vec![shim_dir];
    paths.extend(std::env::split_paths(&fixture_path()));
    let path = std::env::join_paths(paths).expect("Git shim PATH");
    let real_git = real_tool("git");
    let child = fixture.spawn_rust_dot_with_bash_and(&["update", "--quiet"], |command| {
        command
            .env("PATH", &path)
            .env("DOT_TEST_REAL_GIT", &real_git)
            .env("DOT_TEST_GIT_SYNC_READY", &marker);
    });

    let cancelled = cancel_after_marker(child, &marker, || ());

    assert!(
        cancelled.ready,
        "Git sync did not reach its blocking command"
    );
    assert!(
        cancelled.worker_identity_valid,
        "Git sync was not isolated into an owned session"
    );
    assert_eq!(cancelled.signal_result, 0, "send SIGTERM to Dot");
    assert!(
        cancelled.exited,
        "Dot did not stop boundedly during Git sync"
    );
    assert!(cancelled.worker_gone, "TERM-ignoring Git child survived");
    assert_eq!(
        cancelled.output.status.code(),
        Some(143),
        "cancelled Git status; {}",
        cancelled_output_detail(&cancelled.output)
    );
    assert!(
        !fixture.client.home.join("merge-after-git-cancel").exists(),
        "update advanced to a later stage after Git cancellation"
    );
}

#[cfg(unix)]
#[test]
fn direct_signal_during_fetch_does_not_start_git_cleanup_queries() {
    let fixture = NativeUpdateFixture::stage();
    let shim_dir = fixture.client.scope.path().join("blocking-fetch-git-bin");
    std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
    let marker = fixture.client.home.join("git-fetch-ready");
    let later = fixture.client.home.join("git-after-fetch-cancel");
    let git_shim = shim_dir.join("git");
    dot_test_support::install_fixture_executable(
        &git_shim,
        br#"#!/bin/sh
case " $* " in
  *" fetch "*)
    trap '' TERM
    printf '%s\n' "$$" >"$DOT_TEST_GIT_FETCH_READY"
    i=0; while [ "$i" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; exit 1
    ;;
  *" rev-parse --absolute-git-dir "*)
    if [ -s "$DOT_TEST_GIT_FETCH_READY" ]; then
      : >"$DOT_TEST_GIT_AFTER_FETCH_CANCEL"
    fi
    ;;
esac
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
        0o755,
    )
    .expect("install Git shim");
    let mut paths = vec![shim_dir];
    paths.extend(std::env::split_paths(&fixture_path()));
    let path = std::env::join_paths(paths).expect("Git shim PATH");
    let real_git = real_tool("git");
    let child = fixture.spawn_rust_dot_with_bash_and(&["fetch"], |command| {
        command
            .env("PATH", &path)
            .env("DOT_TEST_REAL_GIT", &real_git)
            .env("DOT_TEST_GIT_FETCH_READY", &marker)
            .env("DOT_TEST_GIT_AFTER_FETCH_CANCEL", &later);
    });

    let cancelled = cancel_after_marker(child, &marker, || ());

    assert!(
        cancelled.ready,
        "Git fetch did not reach its blocking command"
    );
    assert!(
        cancelled.worker_in_dot_foreground_group,
        "streaming Git fetch did not retain Dot's foreground process group"
    );
    assert_eq!(cancelled.signal_result, 0, "send SIGTERM to Dot");
    assert!(cancelled.exited, "Dot did not stop boundedly during fetch");
    assert!(cancelled.worker_gone, "TERM-ignoring Git fetch survived");
    assert_eq!(
        cancelled.output.status.code(),
        Some(143),
        "cancelled fetch status; {}",
        cancelled_output_detail(&cancelled.output)
    );
    assert!(
        !later.exists(),
        "fetch started a Git cleanup query after cancellation"
    );
}

/// A re-exec expectation that makes the startup guard run its revision
/// probe; the guard skips the probe without one. The blocking shim never
/// lets the probe answer, so the value is never compared.
#[cfg(unix)]
const BLOCKED_STARTUP_PROBE_EXPECTATION: &str = "0000000000000000000000000000000000000000";

#[cfg(unix)]
#[test]
fn direct_signals_during_startup_git_stop_the_owned_query() {
    for (signal, expected, name) in HANDLED_SIGNAL_CASES {
        let fixture = NativeUpdateFixture::stage()
            .with_merge(b"merge() { : >\"$HOME/merge-after-startup-cancel\"; }\n");
        let shim_dir = fixture
            .client
            .scope
            .path()
            .join(format!("blocking-startup-git-{name}"));
        std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
        let marker = fixture
            .client
            .scope
            .path()
            .join(format!("startup-git-{name}-ready"));
        let git_shim = shim_dir.join("git");
        dot_test_support::install_fixture_executable(
            &git_shim,
            br#"#!/bin/sh
case " $* " in
  *" rev-parse HEAD "*)
    trap '' TERM
    printf '%s\n' "$$" >"$DOT_TEST_GIT_QUERY_READY"
    i=0; while [ "$i" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; exit 1
    ;;
esac
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
            0o755,
        )
        .expect("install Git shim");
        let mut paths = vec![shim_dir];
        paths.extend(std::env::split_paths(&fixture_path()));
        let path = std::env::join_paths(paths).expect("Git shim PATH");
        let real_git = real_tool("git");
        let child = fixture.spawn_rust_dot_with_bash_and(&["update", "--quiet"], |command| {
            command
                .env("PATH", &path)
                .env("DOT_TEST_REAL_GIT", &real_git)
                .env("DOT_TEST_GIT_QUERY_READY", &marker)
                .env(
                    "DOT_REEXEC_EXPECTED_REVISION",
                    BLOCKED_STARTUP_PROBE_EXPECTATION,
                );
        });

        let cancelled = cancel_after_marker_with_signal(child, &marker, signal, || ());

        assert!(cancelled.ready, "startup Git did not start for {name}");
        assert!(
            cancelled.worker_identity_valid,
            "startup Git was not isolated for {name}"
        );
        assert_eq!(cancelled.signal_result, 0, "send {name} to Dot");
        assert!(cancelled.exited, "Dot did not stop boundedly for {name}");
        assert!(cancelled.worker_gone, "startup Git survived {name}");
        assert_eq!(
            cancelled.output.status.code(),
            Some(expected),
            "startup Git status for {name}; {}",
            cancelled_output_detail(&cancelled.output)
        );
        assert!(
            !fixture
                .client
                .home
                .join("merge-after-startup-cancel")
                .exists(),
            "update advanced after startup cancellation for {name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn informational_commands_own_their_blocking_startup_git_probe() {
    for command_name in ["help", "version"] {
        let fixture = NativeUpdateFixture::stage();
        let shim_dir = fixture
            .client
            .scope
            .path()
            .join(format!("blocking-info-git-{command_name}"));
        std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
        let marker = fixture
            .client
            .scope
            .path()
            .join(format!("info-git-{command_name}-ready"));
        let git_shim = shim_dir.join("git");
        dot_test_support::install_fixture_executable(
            &git_shim,
            br#"#!/bin/sh
case " $* " in
  *" rev-parse HEAD "*)
    trap '' TERM
    printf '%s\n' "$$" >"$DOT_TEST_GIT_QUERY_READY"
    i=0; while [ "$i" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; exit 1
    ;;
esac
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
            0o755,
        )
        .expect("install Git shim");
        let mut paths = vec![shim_dir];
        paths.extend(std::env::split_paths(&fixture_path()));
        let path = std::env::join_paths(paths).expect("Git shim PATH");
        let real_git = real_tool("git");
        let child = fixture.spawn_rust_dot_with_bash_and(&[command_name], |command| {
            command
                .env("PATH", &path)
                .env("DOT_TEST_REAL_GIT", &real_git)
                .env("DOT_TEST_GIT_QUERY_READY", &marker)
                .env(
                    "DOT_REEXEC_EXPECTED_REVISION",
                    BLOCKED_STARTUP_PROBE_EXPECTATION,
                );
        });

        let cancelled = cancel_after_marker(child, &marker, || ());

        assert!(cancelled.ready, "{command_name} Git probe did not start");
        assert!(
            cancelled.worker_identity_valid,
            "{command_name} Git probe was not isolated"
        );
        assert_eq!(
            cancelled.output.status.code(),
            Some(143),
            "{command_name} Git probe status; {}",
            cancelled_output_detail(&cancelled.output)
        );
        assert!(cancelled.worker_gone, "{command_name} Git probe survived");
    }
}

#[cfg(unix)]
#[test]
fn direct_signals_during_crontab_stop_the_owned_query() {
    for (signal, expected, name) in HANDLED_SIGNAL_CASES {
        let fixture = NativeUpdateFixture::stage();
        let shim_dir = fixture
            .client
            .scope
            .path()
            .join(format!("blocking-crontab-{name}"));
        std::fs::create_dir_all(&shim_dir).expect("crontab shim directory");
        let marker = fixture
            .client
            .scope
            .path()
            .join(format!("crontab-{name}-ready"));
        let crontab = shim_dir.join("crontab");
        dot_test_support::install_fixture_executable(
            &crontab,
            b"#!/bin/sh\ntrap '' TERM\nprintf '%s\\n' \"$$\" >\"$DOT_TEST_CRONTAB_READY\"\ni=0; while [ \"$i\" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; exit 1\n",
            0o755,
        )
        .expect("install crontab shim");
        let mut paths = vec![shim_dir];
        paths.extend(std::env::split_paths(&fixture_path()));
        let path = std::env::join_paths(paths).expect("crontab shim PATH");
        let child = fixture.spawn_rust_dot_with_bash_and(&["cron"], |command| {
            command
                .env("PATH", &path)
                .env("DOT_TEST_CRONTAB_READY", &marker);
        });

        let cancelled = cancel_after_marker_with_signal(child, &marker, signal, || ());

        assert!(cancelled.ready, "crontab did not start for {name}");
        assert!(
            cancelled.worker_identity_valid,
            "crontab was not isolated for {name}"
        );
        assert_eq!(cancelled.signal_result, 0, "send {name} to Dot");
        assert!(cancelled.exited, "Dot did not stop boundedly for {name}");
        assert!(cancelled.worker_gone, "crontab survived {name}");
        assert_eq!(
            cancelled.output.status.code(),
            Some(expected),
            "crontab status for {name}; {}",
            cancelled_output_detail(&cancelled.output)
        );
    }
}

#[test]
fn handoff_variables_never_reach_children_of_the_process_environment() {
    // A release handoff passes these through `execve`. Children spawned
    // without an explicit environment (`crontab` here, `git pull` and its
    // helpers in an update) must not inherit them: a long-lived helper would
    // carry the expected revision into every later `dot`.
    let fixture = NativeUpdateFixture::stage();
    let shim_dir = fixture.client.scope.path().join("env-crontab-bin");
    std::fs::create_dir_all(&shim_dir).expect("crontab shim directory");
    let crontab = shim_dir.join("crontab");
    dot_test_support::install_fixture_executable(
        &crontab,
        b"#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"${DOT_UPDATE_LOCK_TOKEN-unset}\" \"${DOT_REEXEC_ONCE-unset}\" \"${DOT_REEXEC_STARTED-unset}\" \"${DOT_UPDATE_WARNED-unset}\"\n",
        0o755,
    )
    .expect("install crontab shim");
    let mut paths = vec![shim_dir];
    paths.extend(std::env::split_paths(&fixture_path()));
    let path = std::env::join_paths(paths).expect("crontab shim PATH");
    let output = fixture.rust_dot_with_bash_and(&["cron"], |command| {
        command
            .env("PATH", &path)
            .env("DOT_UPDATE_LOCK_TOKEN", "claim")
            .env("DOT_REEXEC_ONCE", "1")
            .env("DOT_REEXEC_STARTED", "1")
            .env("DOT_UPDATE_WARNED", "an earlier warning");
    });
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "unset|unset|unset|unset\n"
    );
}

#[cfg(unix)]
#[test]
fn direct_signal_during_legacy_identity_selection_stops_the_owned_query() {
    let fixture = NativeUpdateFixture::stage();
    let shim_dir = fixture
        .client
        .scope
        .path()
        .join("blocking-legacy-select-bin");
    std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
    let marker = fixture.client.scope.path().join("legacy-select-ready");
    let git_shim = shim_dir.join("git");
    dot_test_support::install_fixture_executable(
        &git_shim,
        br#"#!/bin/sh
case " $* " in
  *" rev-parse --absolute-git-dir "*)
    trap '' TERM
    printf '%s\n' "$$" >"$DOT_TEST_GIT_QUERY_READY"
    i=0; while [ "$i" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; exit 1
    ;;
esac
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
        0o755,
    )
    .expect("install Git shim");
    let mut paths = vec![shim_dir];
    paths.extend(std::env::split_paths(&fixture_path()));
    let path = std::env::join_paths(paths).expect("Git shim PATH");
    let real_git = real_tool("git");
    let mut command = bin();
    repos_env(&mut command, &fixture.client);
    let child = command
        .arg("status")
        .env("PATH", &path)
        .env("DOT_TEST_REAL_GIT", &real_git)
        .env("DOT_TEST_GIT_QUERY_READY", &marker)
        .spawn()
        .expect("spawn status during legacy identity selection");

    let cancelled = cancel_after_marker(child, &marker, || ());

    assert!(cancelled.ready, "legacy identity query did not start");
    assert!(
        cancelled.worker_identity_valid,
        "legacy identity query was not isolated into an owned session"
    );
    assert_eq!(cancelled.signal_result, 0, "send SIGTERM to Dot");
    assert!(
        cancelled.exited,
        "Dot did not stop boundedly during legacy identity selection"
    );
    assert!(
        cancelled.worker_gone,
        "TERM-ignoring legacy identity query survived"
    );
    assert_eq!(
        cancelled.output.status.code(),
        Some(143),
        "cancelled legacy identity status; {}",
        cancelled_output_detail(&cancelled.output)
    );
}

#[cfg(unix)]
#[test]
fn init_host_git_prefers_the_fixture_shim() {
    // Plain TempDir, not new_exec: the shim is selection-only (mode bits
    // are inspected, never executed), and an exec dir under target/
    // would sit inside the source root and be excluded by design.
    let home = TempDir::new("cli-hostgit-home").expect("home");
    let state = TempDir::new("cli-hostgit-state").expect("state");
    let shim_dir = state.path().join("blocking-init-git-bin");
    std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
    let git_shim = shim_dir.join("git");
    dot_test_support::install_fixture_executable(&git_shim, b"#!/bin/sh\nexit 0\n", 0o755)
        .expect("install Git shim");
    let mut paths = vec![shim_dir.clone()];
    paths.extend(std::env::split_paths(&fixture_path()));
    let path = std::env::join_paths(paths).expect("Git shim PATH");
    let selected = dot::init_client_identity::select_host_git(
        &home.path().to_string_lossy(),
        env!("CARGO_MANIFEST_DIR"),
        path.to_string_lossy().as_ref(),
    );
    assert_eq!(
        selected.as_deref(),
        Some(git_shim.to_string_lossy().as_ref()),
        "host git must pin the fixture shim, not ambient git"
    );
}

#[test]
fn real_tool_skips_the_passwd_launcher_when_home_is_mutated() {
    // Fully synthetic: a "passwd home" dir holding a launcher shim first
    // on PATH, a second dir holding the real tool, and ambient HOME
    // pointing at a third dir entirely. Selection must skip the passwd
    // launcher. Pre-fix (ambient-HOME-only exclusion) this selects the
    // shim and fails — the control below proves the scenario bites.
    // Nothing here touches process state, so the pin cannot race
    // parallel readers the way a HOME-mutating test would. The shims are
    // selection-only (`is_file` probes, never executed), so plain
    // TempDir is correct.
    let passwd_home = TempDir::new("cli-passwd-home").expect("passwd home");
    let launcher_dir = passwd_home.path().join(".local/bin");
    std::fs::create_dir_all(&launcher_dir).expect("launcher dir");
    let launcher = launcher_dir.join("git");
    std::fs::write(&launcher, b"#!/bin/sh\nexit 0\n").expect("launcher shim");
    let real_dir = TempDir::new("cli-real-tool-dir").expect("real dir");
    let real = real_dir.path().join("git");
    std::fs::write(&real, b"#!/bin/sh\nexit 0\n").expect("real shim");
    let ambient_home = TempDir::new("cli-ambient-home").expect("ambient home");
    let path = std::env::join_paths([launcher_dir.as_os_str(), real_dir.path().as_os_str()])
        .expect("synthetic PATH");
    let launchers = launcher_paths(
        "git",
        Some(ambient_home.path().as_os_str()),
        Some(passwd_home.path()),
    );
    assert_eq!(
        select_real_tool("git", &path, &launchers),
        real,
        "passwd launcher must be excluded even when ambient HOME points elsewhere"
    );
    let without_fallback = launcher_paths("git", Some(ambient_home.path().as_os_str()), None);
    assert_eq!(
        select_real_tool("git", &path, &without_fallback),
        launcher,
        "control must select the shim when the passwd fallback is absent"
    );
}

#[cfg(unix)]
#[test]
fn direct_signals_during_init_git_clone_stop_the_owned_query() {
    for (signal, expected, name) in HANDLED_SIGNAL_CASES {
        let home = TempDir::new(&format!("cli-init-signal-{name}-home")).expect("home");
        let state = TempDir::new(&format!("cli-init-signal-{name}-state")).expect("state");
        let shim_dir = state.path().join("blocking-init-git-bin");
        std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
        let marker = state.path().join("init-git-ready");
        // macOS refuses nonexistent `file://` origins at identity time
        // (BSD `realpath` parity), so the origin must exist for the
        // clone step to start there; the shim intercepts before any
        // real Git reads it.
        let origin = state.path().join("hup-origin");
        std::fs::create_dir_all(&origin).expect("origin dir");
        let origin_url = format!("file://{}", origin.display());
        let git_shim = shim_dir.join("git");
        dot_test_support::install_fixture_executable(
            &git_shim,
            br#"#!/bin/sh
case " $* " in
  *" clone "*)
    trap '' TERM
    printf '%s\n' "$$" >"$DOT_TEST_GIT_QUERY_READY"
    i=0; while [ "$i" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; exit 1
    ;;
esac
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
            0o755,
        )
        .expect("install Git shim");
        let mut paths = vec![shim_dir];
        paths.extend(std::env::split_paths(&fixture_path()));
        let path = std::env::join_paths(paths).expect("Git shim PATH");
        let real_git = real_tool("git");
        let mut command = init_bin(&home, &state);
        let child = command
            .args(["init", "--yes", "--branch", "main"])
            .arg(&origin_url)
            .env("PATH", &path)
            .env("DOT_TEST_REAL_GIT", &real_git)
            .env("DOT_TEST_GIT_QUERY_READY", &marker)
            .env("DOT_INIT_SKIP_PROVIDER", "1")
            .spawn()
            .expect("spawn init during Git clone");

        let cancelled = cancel_after_marker_with_signal(child, &marker, signal, || ());

        assert!(
            cancelled.ready,
            "init Git clone did not start for {name}; status={:?} exited={} signal_result={} {}",
            cancelled.output.status.code(),
            cancelled.exited,
            cancelled.signal_result,
            cancelled_output_detail(&cancelled.output)
        );
        assert!(
            cancelled.worker_identity_valid,
            "init Git clone was not isolated for {name}"
        );
        assert_eq!(cancelled.signal_result, 0, "send {name} to Dot");
        assert!(cancelled.exited, "Dot did not stop boundedly for {name}");
        assert!(cancelled.worker_gone, "init Git clone survived {name}");
        assert_eq!(
            cancelled.output.status.code(),
            Some(expected),
            "init Git clone status for {name}; {}",
            cancelled_output_detail(&cancelled.output)
        );
        assert!(
            !home.path().join(".dotfiles").exists(),
            "init published the live Git directory after {name}"
        );
        assert!(
            !state.path().join("dot/init/completed").exists(),
            "init published its completed record after {name}"
        );
    }
}

#[cfg(unix)]
fn assert_signal_during_missing_overlay_clone(signal: i32, expected: i32, name: &str) {
    let fixture = NativeUpdateFixture::stage()
        .with_merge(b"merge() { : >\"$HOME/merge-after-clone-cancel\"; }\n");
    std::fs::remove_dir_all(&fixture.client.overlay).expect("remove overlay checkout");
    let shim_dir = fixture
        .client
        .scope
        .path()
        .join(format!("blocking-overlay-clone-{name}"));
    std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
    let marker = fixture
        .client
        .scope
        .path()
        .join(format!("overlay-clone-{name}-ready"));
    let git_shim = shim_dir.join("git");
    dot_test_support::install_fixture_executable(
        &git_shim,
        br#"#!/bin/sh
case " $* " in
  *" clone --quiet --no-hardlinks "*)
    trap '' TERM
    printf '%s\n' "$$" >"$DOT_TEST_GIT_QUERY_READY"
    i=0; while [ "$i" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; exit 1
    ;;
esac
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
        0o755,
    )
    .expect("install Git shim");
    let mut paths = vec![shim_dir];
    paths.extend(std::env::split_paths(&fixture_path()));
    let path = std::env::join_paths(paths).expect("Git shim PATH");
    let real_git = real_tool("git");
    let child = fixture.spawn_rust_dot_with_bash_and(&["update", "--quiet"], |command| {
        command
            .env("PATH", &path)
            .env("DOT_TEST_REAL_GIT", &real_git)
            .env("DOT_TEST_GIT_QUERY_READY", &marker);
    });

    let cancelled = cancel_after_marker_with_signal(child, &marker, signal, || ());

    assert!(
        cancelled.ready,
        "overlay clone did not start for {name}; status={:?}; stdout={}; stderr={}",
        cancelled.output.status,
        String::from_utf8_lossy(&cancelled.output.stdout),
        String::from_utf8_lossy(&cancelled.output.stderr),
    );
    assert!(
        cancelled.worker_identity_valid,
        "overlay clone was not isolated for {name}"
    );
    assert_eq!(cancelled.signal_result, 0, "send {name} to Dot");
    assert!(cancelled.exited, "Dot did not stop boundedly for {name}");
    assert!(cancelled.worker_gone, "overlay clone survived {name}");
    assert_eq!(
        cancelled.output.status.code(),
        Some(expected),
        "overlay clone status for {name}; {}",
        cancelled_output_detail(&cancelled.output)
    );
    assert!(
        !fixture.client.overlay.exists(),
        "missing overlay was published after {name}"
    );
    assert!(
        !fixture
            .client
            .home
            .join("merge-after-clone-cancel")
            .exists(),
        "update advanced after overlay-clone cancellation for {name}"
    );
    let staged = std::fs::read_dir(&fixture.client.home)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().contains(".clone."));
    assert!(!staged, "overlay clone stage survived {name}");
}

#[cfg(unix)]
#[test]
fn direct_hup_during_missing_overlay_clone_stops_before_publication() {
    assert_signal_during_missing_overlay_clone(libc::SIGHUP, 129, "hup");
}

#[cfg(unix)]
#[test]
fn direct_int_during_missing_overlay_clone_stops_before_publication() {
    assert_signal_during_missing_overlay_clone(libc::SIGINT, 130, "int");
}

#[cfg(unix)]
#[test]
fn direct_quit_during_missing_overlay_clone_stops_before_publication() {
    assert_signal_during_missing_overlay_clone(libc::SIGQUIT, 131, "quit");
}

#[cfg(unix)]
#[test]
fn direct_term_during_missing_overlay_clone_stops_before_publication() {
    assert_signal_during_missing_overlay_clone(libc::SIGTERM, 143, "term");
}

#[cfg(unix)]
#[test]
fn update_native_config_reads_survive_the_pull_phase() {
    // `ensure_repo_config` runs before the pull phase and again in
    // the link phase; fetch and rebase never write config, so the
    // pull phase deliberately does not invalidate the config cache
    // and the link-phase ensure shares the pre-pull reads. A
    // counting shim proxies every invocation to real git: a
    // successful run (both ensures execute) must read each key
    // exactly once.
    let fixture = NativeUpdateFixture::stage();
    // Start compliant: a mismatched key would repair (write) in the
    // pre-pull ensure, which correctly invalidates and re-reads.
    // The memo case under test is read-only sharing.
    let base_git_dir = fixture.client.home.join(".dotfiles");
    for (key, value) in [
        ("core.fsmonitor", "false"),
        ("status.showUntrackedFiles", "no"),
    ] {
        let status = fixture_git()
            .arg(format!("--git-dir={}", base_git_dir.display()))
            .arg(format!("--work-tree={}", fixture.client.home.display()))
            .args(["config", key, value])
            .status()
            .expect("seed compliant base config");
        assert!(status.success(), "seed {key}={value}");
    }
    let shim_dir = fixture.client.scope.path().join("counting-config-bin");
    std::fs::create_dir_all(&shim_dir).expect("config shim directory");
    let log = fixture.client.scope.path().join("config-invocations.log");
    let git_shim = shim_dir.join("git");
    dot_test_support::install_fixture_executable(
        &git_shim,
        b"#!/bin/sh\nprintf '%s\\n' \"$*\" >>\"$DOT_TEST_CONFIG_LOG\"\nexec \"$DOT_TEST_REAL_GIT\" \"$@\"\n",
        0o755,
    )
    .expect("install config shim");
    let mut paths = vec![shim_dir];
    paths.extend(std::env::split_paths(&fixture_path()));
    let path = std::env::join_paths(paths).expect("config shim PATH");
    let real_git = real_tool("git");
    let output = fixture.rust_dot_with_bash_and(&["update"], |command| {
        command
            .env("PATH", &path)
            .env("DOT_TEST_REAL_GIT", &real_git)
            .env("DOT_TEST_CONFIG_LOG", &log);
    });
    assert_eq!(
        output.status.code(),
        Some(0),
        "update code\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        has_bytes(&output.stdout, b"Reload your shell"),
        "successful update completion: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let invocations = std::fs::read_to_string(&log).expect("config invocation log");
    for key in [
        "config --bool core.fsmonitor",
        "config status.showUntrackedFiles",
    ] {
        assert_eq!(
            invocations.matches(key).count(),
            1,
            "config read count for {key}; log:\n{invocations}"
        );
    }
}

#[cfg(unix)]
fn stage_sync_none_overlay_link(client: &ReposClient) -> (PathBuf, PathBuf, PathBuf) {
    let source = client.overlay.join("home/linked-from-overlay");
    std::fs::create_dir_all(source.parent().expect("overlay home"))
        .expect("overlay home directory");
    std::fs::write(&source, b"overlay\n").expect("overlay source");
    std::fs::write(
        client.xdg.join("dot/overlays.d/10-alpha.conf"),
        format!("path={}\nsync=none\n", client.overlay.display()),
    )
    .expect("local overlay descriptor");
    let destination = client.home.join("linked-from-overlay");
    let manifest = client.home.join(".local/state/dot/overlay-links");
    let pending = client.home.join(".local/state/dot/overlay-links.pending");
    (destination, manifest, pending)
}

#[cfg(unix)]
#[test]
fn direct_signal_during_base_tracked_query_prevents_overlay_mutation() {
    let fixture = NativeUpdateFixture::stage();
    let (destination, manifest, pending) = stage_sync_none_overlay_link(&fixture.client);
    let shim_dir = fixture
        .client
        .scope
        .path()
        .join("blocking-base-tracked-bin");
    std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
    let marker = fixture.client.scope.path().join("base-tracked-ready");
    let git_shim = shim_dir.join("git");
    dot_test_support::install_fixture_executable(
        &git_shim,
        br#"#!/bin/sh
last=
for arg do last=$arg; done
if [ "$last" = ls-files ]; then
  trap '' TERM
  printf '%s\n' "$$" >"$DOT_TEST_GIT_QUERY_READY"
  i=0; while [ "$i" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; exit 1
fi
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
        0o755,
    )
    .expect("install Git shim");
    let mut paths = vec![shim_dir];
    paths.extend(std::env::split_paths(&fixture_path()));
    let path = std::env::join_paths(paths).expect("Git shim PATH");
    let real_git = real_tool("git");
    let child = fixture.spawn_rust_dot_with_bash_and(&["update"], |command| {
        command
            .env("PATH", &path)
            .env("DOT_TEST_REAL_GIT", &real_git)
            .env("DOT_TEST_GIT_QUERY_READY", &marker);
    });

    let cancelled = cancel_after_marker(child, &marker, || ());

    assert!(cancelled.ready, "base tracked query did not start");
    assert!(cancelled.worker_identity_valid, "query was not isolated");
    assert_eq!(
        cancelled.output.status.code(),
        Some(143),
        "base tracked query status; {}",
        cancelled_output_detail(&cancelled.output)
    );
    assert!(cancelled.worker_gone, "base tracked query survived");
    assert!(!destination.exists(), "overlay destination changed");
    assert!(!manifest.exists(), "overlay manifest was published");
    assert!(!pending.exists(), "overlay pending authority was published");
}

#[cfg(unix)]
#[test]
fn base_tracked_output_overflow_fails_before_overlay_mutation() {
    let fixture = NativeUpdateFixture::stage();
    let (destination, manifest, pending) = stage_sync_none_overlay_link(&fixture.client);
    let shim_dir = fixture
        .client
        .scope
        .path()
        .join("overflow-base-tracked-bin");
    std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
    let marker = fixture
        .client
        .scope
        .path()
        .join("base-tracked-overflow-ready");
    let git_shim = shim_dir.join("git");
    dot_test_support::install_fixture_executable(
        &git_shim,
        br#"#!/bin/sh
last=
for arg do last=$arg; done
if [ "$last" = ls-files ]; then
  trap '' TERM
  : >"$DOT_TEST_GIT_QUERY_READY"
  head -c 16785408 /dev/zero
  exit 0
fi
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
        0o755,
    )
    .expect("install Git shim");
    let mut paths = vec![shim_dir];
    paths.extend(std::env::split_paths(&fixture_path()));
    let path = std::env::join_paths(paths).expect("Git shim PATH");
    let real_git = real_tool("git");
    let started = Instant::now();
    let output = fixture.rust_dot_with_bash_and(&["update"], |command| {
        command
            .env("PATH", &path)
            .env("DOT_TEST_REAL_GIT", &real_git)
            .env("DOT_TEST_GIT_QUERY_READY", &marker);
    });

    assert!(marker.exists(), "base tracked overflow query did not start");
    assert_eq!(output.status.code(), Some(1));
    // The bound guards against hangs, not performance: a full `update`
    // run supervises dozens of queries, and every macOS stop takes
    // ps-spawn host snapshots, so a saturated parallel runner inflates
    // the total far beyond the overflow capture itself.
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "base tracked overflow was not bounded"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("repository inspection output exceeded its safety limit"),
        "missing stable overflow diagnostic: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!destination.exists(), "overlay destination changed");
    assert!(!manifest.exists(), "overlay manifest was published");
    assert!(!pending.exists(), "overlay pending authority was published");
}

#[cfg(unix)]
#[test]
fn direct_signal_during_post_fetch_query_stops_the_owned_command() {
    let fixture = NativeUpdateFixture::stage();
    let shim_dir = fixture
        .client
        .scope
        .path()
        .join("blocking-post-fetch-git-bin");
    std::fs::create_dir_all(&shim_dir).expect("Git shim directory");
    let fetched = fixture.client.home.join("git-fetch-finished");
    let marker = fixture.client.home.join("git-post-fetch-query-ready");
    let git_shim = shim_dir.join("git");
    dot_test_support::install_fixture_executable(
        &git_shim,
        br#"#!/bin/sh
case " $* " in
  *" fetch "*)
    "$DOT_TEST_REAL_GIT" "$@"
    rc=$?
    : >"$DOT_TEST_GIT_FETCH_FINISHED"
    exit "$rc"
    ;;
  *" rev-parse --absolute-git-dir "*)
    if [ -e "$DOT_TEST_GIT_FETCH_FINISHED" ]; then
      trap '' TERM
      printf '%s\n' "$$" >"$DOT_TEST_GIT_QUERY_READY"
      i=0; while [ "$i" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; exit 1
    fi
    ;;
esac
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
        0o755,
    )
    .expect("install Git shim");
    let mut paths = vec![shim_dir];
    paths.extend(std::env::split_paths(&fixture_path()));
    let path = std::env::join_paths(paths).expect("Git shim PATH");
    let real_git = real_tool("git");
    let child = fixture.spawn_rust_dot_with_bash_and(&["fetch"], |command| {
        command
            .env("PATH", &path)
            .env("DOT_TEST_REAL_GIT", &real_git)
            .env("DOT_TEST_GIT_FETCH_FINISHED", &fetched)
            .env("DOT_TEST_GIT_QUERY_READY", &marker);
    });

    let cancelled = cancel_after_marker(child, &marker, || fetched.exists());

    assert!(cancelled.ready, "post-fetch Git query did not start");
    assert_eq!(cancelled.observed, Some(true), "fetch did not finish first");
    assert!(
        cancelled.worker_identity_valid,
        "post-fetch Git query was not isolated into an owned session"
    );
    assert_eq!(cancelled.signal_result, 0, "send SIGTERM to Dot");
    assert!(
        cancelled.exited,
        "Dot did not stop boundedly during the post-fetch query"
    );
    assert!(
        cancelled.worker_gone,
        "TERM-ignoring post-fetch Git query survived"
    );
    assert_eq!(
        cancelled.output.status.code(),
        Some(143),
        "cancelled post-fetch status; {}",
        cancelled_output_detail(&cancelled.output)
    );
}

#[cfg(unix)]
#[test]
fn update_native_signal_during_merge_retains_lifecycle_state_and_skips_normalization() {
    let fixture = NativeUpdateFixture::stage()
        .with_merge(b"merge() { :; }\n")
        .with_profile_retirement();
    assert_native_silent(
        &fixture.rust_dot_with_bash(&["update", "--quiet"]),
        "merge cancellation setup",
    );
    let ledger = fixture
        .client
        .home
        .join(".local/state/dot/profile-overlay-lifecycle-v1");
    let ledger_before = std::fs::read(&ledger).expect("setup lifecycle ledger");
    assert!(
        ledger_before
            .windows(b"alpha|".len())
            .any(|row| row == b"alpha|"),
        "setup grants alpha lifecycle authority"
    );

    std::fs::write(
        fixture
            .client
            .home
            .join("extensions/merge-hooks.d/10-config.sh"),
        b"merge() {\n  trap '' TERM\n  printf '%s\\n' \"$BASHPID\" >\"$HOME/merge-cancel-ready\"\n  i=0; while [ \"$i\" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; return 1\n}\n",
    )
    .expect("blocking merge hook");
    std::fs::write(
        fixture.client.xdg.join("dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndefault_profile=dev\n",
    )
    .expect("switch profile");

    let marker = fixture.client.home.join("merge-cancel-ready");
    let child = fixture.spawn_rust_dot_with_bash(&["update", "--quiet"]);
    let cancelled = cancel_after_marker(child, &marker, || {
        (
            std::fs::read(fixture.client.home.join("alpha-retired")),
            arm_base_stat_sentinel(&fixture.client),
        )
    });

    assert!(
        cancelled.ready,
        "merge hook did not publish its readiness marker; status={:?}; stdout={}; stderr={}",
        cancelled.output.status,
        String::from_utf8_lossy(&cancelled.output.stdout),
        String::from_utf8_lossy(&cancelled.output.stderr),
    );
    assert!(
        cancelled.worker_identity_valid,
        "merge marker did not identify its private session leader"
    );
    let (retired, dirty) = cancelled.observed.expect("pre-signal merge observations");
    assert_eq!(retired.expect("retirement marker"), b"alpha|0");
    let dirty = dirty.expect("arm base stat sentinel");
    assert!(
        dirty.status.success(),
        "inspect armed stat sentinel: {}",
        String::from_utf8_lossy(&dirty.stderr)
    );
    assert_eq!(dirty.stdout, b"tracked.txt\n", "stat sentinel precondition");
    assert_eq!(cancelled.signal_result, 0, "send SIGTERM to Dot");
    assert!(
        cancelled.exited,
        "Dot did not exit within the cancellation deadline"
    );
    assert!(
        cancelled.worker_gone,
        "Dot returned while the merge worker was still alive"
    );
    assert_eq!(
        cancelled.output.status.code(),
        Some(143),
        "cancelled merge status; {}",
        cancelled_output_detail(&cancelled.output)
    );
    assert_eq!(
        std::fs::read(&ledger).expect("retained lifecycle ledger"),
        ledger_before,
        "cancellation must not commit the staged retirement"
    );
    let dirty = repos_git_prefix_output(
        &fixture.client.base_git_dir,
        &fixture.client.home,
        &["diff-files", "--name-only", "--", "tracked.txt"],
    )
    .expect("inspect retained stat sentinel");
    assert!(dirty.status.success());
    assert_eq!(
        dirty.stdout, b"tracked.txt\n",
        "cancellation must skip cleanup normalization"
    );
    assert!(
        !fixture
            .client
            .home
            .join(".local/state/dot/update.lock")
            .exists(),
        "cancellation releases the update lock"
    );
}

#[test]
fn update_native_profile_base_selection_rejects_fallback() {
    let fixture = NativeUpdateFixture::stage().with_base_profile();
    fixture.reject_fallback();
    assert_native_silent(
        &fixture.rust_dot(&["update", "--quiet"]),
        "profile base selection",
    );
}

#[test]
fn update_native_profile_addition_discovered_after_base_pull_stays_native() {
    let fixture = NativeUpdateFixture::stage().with_base_discovered_profile_addition();
    assert_native_silent(
        &fixture.rust_dot_with_bash_and(&["update", "--quiet"], |cmd| {
            cmd.env("XDG_CONFIG_HOME", fixture.client.home.join(".config"));
        }),
        "profile addition after base pull",
    );
    let target = fixture.client.home.join(".config/profile/value");
    assert!(target.is_symlink(), "final profile value is a managed link");
    assert_eq!(
        std::fs::read(&target).expect("final profile value"),
        b"beta\n"
    );
    assert!(
        fixture.client.home.join(".dotfiles-beta/.git").is_dir(),
        "additions phase cloned beta"
    );
    let manifest = fixture.client.home.join(".local/state/dot/overlay-links");
    assert!(
        std::fs::read_to_string(manifest)
            .expect("overlay manifest")
            .contains("beta"),
        "final manifest names the post-base addition"
    );
    assert_eq!(
        std::fs::read(fixture.client.home.join("post-base-pre-sync"))
            .expect("post-base hook marker"),
        b"reconcile",
        "a hook introduced by the base refresh runs in final reconcile"
    );
}

#[test]
fn update_native_profile_selector_conflict_rejects_fallback() {
    // This is the post-base selector phase: both selectors are valid and
    // trusted, but their different profiles must freeze the generation with a
    // profile error rather than leave native execution.
    let fixture = NativeUpdateFixture::stage().with_conflicting_profile_selectors();
    fixture.reject_fallback();
    let output = fixture.rust_dot(&["update", "--quiet"]);
    assert_eq!(output.status.code(), Some(1), "selector conflict status");
    assert!(
        output
            .stderr
            .starts_with(b"dot: profile: equally specific selectors choose base and dev"),
        "selector conflict stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output
            .stderr
            .windows(b"UNEXPECTED-FALLBACK".len())
            .any(|window| window == b"UNEXPECTED-FALLBACK")
    );
}

#[test]
fn update_native_profile_downgrade_retires_lifecycle_state() {
    // First establish alpha's lifecycle authority. Then switch the persisted
    // default profile to beta: the native two-phase driver must link beta,
    // execute alpha's trusted deactivation hook, and commit the emptied ledger.
    let fixture = NativeUpdateFixture::stage().with_profile_retirement();
    assert_native_silent(
        &fixture.rust_dot_with_bash(&["update", "--quiet"]),
        "profile setup",
    );
    assert!(
        !fixture.client.home.join("alpha-retired").exists(),
        "an eligible active overlay must not be deactivated during setup"
    );
    let ledger = fixture
        .client
        .home
        .join(".local/state/dot/profile-overlay-lifecycle-v1");
    assert!(
        std::fs::read_to_string(&ledger)
            .expect("setup ledger")
            .contains("alpha|")
    );
    let refreshed_extensions = fixture.client.home.join("extensions-next");
    std::fs::create_dir(&refreshed_extensions).expect("refreshed extensions directory");
    std::fs::rename(
        fixture.client.home.join("extensions/retirement-support"),
        refreshed_extensions.join("retirement-support"),
    )
    .expect("move retirement support to refreshed root");
    #[cfg(unix)]
    std::fs::set_permissions(
        &refreshed_extensions,
        std::fs::Permissions::from_mode(0o700),
    )
    .expect("private refreshed extensions directory");
    std::fs::write(
        fixture.client.xdg.join("dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions-next\ndefault_profile=dev\n",
    )
    .expect("switch profile");

    assert_native_silent(
        &fixture.rust_dot_with_bash(&["update", "--quiet"]),
        "profile downgrade",
    );
    assert_eq!(
        std::fs::read(fixture.client.home.join("alpha-retired")).expect("retirement marker"),
        b"alpha|0",
        "retirement publishes saved identity without active overlays"
    );
    assert!(
        !std::fs::read_to_string(&ledger)
            .expect("committed ledger")
            .contains("alpha|")
    );
    assert!(
        fixture.client.home.join(".dotfiles-beta/.git").is_dir(),
        "beta checkout"
    );
}

#[test]
fn update_native_profile_failed_retirement_preserves_lifecycle_authority() {
    let fixture = NativeUpdateFixture::stage().with_profile_retirement();
    assert_native_silent(
        &fixture.rust_dot_with_bash(&["update", "--quiet"]),
        "profile setup",
    );
    seed_advance(
        &fixture.client.overlay_seed,
        "dot/profile-deactivate",
        b"deactivate() { printf failed >&2; return 7; }\n",
    );
    std::fs::write(
        fixture.client.xdg.join("dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndefault_profile=dev\n",
    )
    .expect("switch profile");

    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"");
    assert!(has_bytes(
        &output.stderr,
        b"profile deactivation failed: alpha"
    ));
    assert!(has_bytes(&output.stderr, b"failed"));
    let ledger = fixture
        .client
        .home
        .join(".local/state/dot/profile-overlay-lifecycle-v1");
    assert!(
        std::fs::read_to_string(ledger)
            .expect("retained ledger")
            .contains("alpha|"),
        "failed retirement keeps alpha in the lifecycle ledger"
    );
    assert_eq!(base_snapshot(&fixture.client), clean_checkout());
    assert_clean_checkout(&fixture.client, "alpha");
    assert_clean_checkout(&fixture.client, "beta");
}

#[cfg(unix)]
#[test]
fn update_native_signal_during_retirement_retains_lifecycle_state_and_skips_normalization() {
    let fixture = NativeUpdateFixture::stage().with_profile_retirement();
    seed_advance(
        &fixture.client.overlay_seed,
        "dot/profile-deactivate",
        b"deactivate() {\n  trap '' TERM\n  printf '%s\\n' \"$BASHPID\" >\"$HOME/retire-cancel-ready\"\n  i=0; while [ \"$i\" -lt 6000 ]; do sleep 0.05; i=$((i + 1)); done; return 1\n}\n",
    );
    assert_native_silent(
        &fixture.rust_dot_with_bash(&["update", "--quiet"]),
        "retirement cancellation setup",
    );
    let ledger = fixture
        .client
        .home
        .join(".local/state/dot/profile-overlay-lifecycle-v1");
    let ledger_before = std::fs::read(&ledger).expect("setup lifecycle ledger");
    assert!(
        ledger_before
            .windows(b"alpha|".len())
            .any(|row| row == b"alpha|"),
        "setup grants alpha lifecycle authority"
    );
    std::fs::write(
        fixture.client.xdg.join("dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndefault_profile=dev\n",
    )
    .expect("switch profile");

    let marker = fixture.client.home.join("retire-cancel-ready");
    let child = fixture.spawn_rust_dot_with_bash(&["update", "--quiet"]);
    let cancelled = cancel_after_marker(child, &marker, || arm_base_stat_sentinel(&fixture.client));

    assert!(
        cancelled.ready,
        "retirement hook did not publish its readiness marker; status={:?}; stdout={}; stderr={}",
        cancelled.output.status,
        String::from_utf8_lossy(&cancelled.output.stdout),
        String::from_utf8_lossy(&cancelled.output.stderr),
    );
    assert!(
        cancelled.worker_identity_valid,
        "retirement marker did not identify its private session leader"
    );
    let dirty = cancelled
        .observed
        .expect("pre-signal retirement observation")
        .expect("arm base stat sentinel");
    assert!(
        dirty.status.success(),
        "inspect armed stat sentinel: {}",
        String::from_utf8_lossy(&dirty.stderr)
    );
    assert_eq!(dirty.stdout, b"tracked.txt\n", "stat sentinel precondition");
    assert_eq!(cancelled.signal_result, 0, "send SIGTERM to Dot");
    assert!(
        cancelled.exited,
        "Dot did not exit within the cancellation deadline"
    );
    assert!(
        cancelled.worker_gone,
        "Dot returned while the retirement worker was still alive"
    );
    assert_eq!(
        cancelled.output.status.code(),
        Some(143),
        "cancelled retirement status; {}",
        cancelled_output_detail(&cancelled.output)
    );
    assert_eq!(
        std::fs::read(&ledger).expect("retained lifecycle ledger"),
        ledger_before,
        "cancellation must retain alpha's lifecycle authority"
    );
    assert!(
        !fixture.client.home.join("alpha-retired").exists(),
        "the blocked retirement hook must not report completion"
    );
    let dirty = repos_git_prefix_output(
        &fixture.client.base_git_dir,
        &fixture.client.home,
        &["diff-files", "--name-only", "--", "tracked.txt"],
    )
    .expect("inspect retained stat sentinel");
    assert!(dirty.status.success());
    assert_eq!(
        dirty.stdout, b"tracked.txt\n",
        "cancellation must skip cleanup normalization"
    );
    assert!(
        !fixture
            .client
            .home
            .join(".local/state/dot/update.lock")
            .exists(),
        "cancellation releases the update lock"
    );
}

#[test]
fn update_native_profile_conflict_after_base_pull_restores_prior_generation() {
    let fixture = NativeUpdateFixture::stage().with_base_profile_rollback();
    fixture.reject_fallback();
    let run = || {
        fixture.rust_dot_with(&["update", "--quiet"], |cmd| {
            cmd.env("XDG_CONFIG_HOME", fixture.client.home.join(".config"));
        })
    };
    assert_native_silent(&run(), "rollback fixture setup");
    let target = fixture.client.home.join(".config/profile/value");
    assert!(target.is_symlink(), "setup profile value is a managed link");
    assert_eq!(
        std::fs::read(&target).expect("setup profile value"),
        b"overlay\n"
    );
    let manifest = fixture.client.home.join(".local/state/dot/overlay-links");
    let manifest_before = std::fs::read(&manifest).expect("setup manifest");

    let selectors = fixture
        .client
        .base_seed
        .join(".config/dot/profile-selectors.d");
    std::fs::create_dir_all(&selectors).expect("base selector directory");
    let user = dot::profiles::current_user().expect("current user");
    seed_advance(
        &fixture.client.base_seed,
        ".config/dot/profile-selectors.d/conflict.conf",
        format!("version=1\nuser={user}\nprofile=dev\n").as_bytes(),
    );

    let output = run();
    assert_eq!(
        output.status.code(),
        Some(1),
        "new selector conflict status"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("equally specific selectors choose dev and base"),
        "native conflict stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output
            .stderr
            .windows(b"UNEXPECTED-FALLBACK".len())
            .any(|row| row == b"UNEXPECTED-FALLBACK"),
        "profile conflict must not leave native execution"
    );
    assert!(target.is_symlink(), "rollback restores the managed link");
    assert_eq!(
        std::fs::read(&target).expect("restored profile value"),
        b"overlay\n"
    );
    assert_eq!(
        std::fs::read(&manifest).expect("restored manifest"),
        manifest_before,
        "rollback keeps the prior manifest generation"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct CheckoutSnapshot {
    head_at_upstream: bool,
    porcelain: Vec<u8>,
}

fn clean_checkout() -> CheckoutSnapshot {
    CheckoutSnapshot {
        head_at_upstream: true,
        porcelain: Vec::new(),
    }
}

fn assert_clean_checkout(client: &ReposClient, name: &str) {
    assert_eq!(
        checkout_snapshot(&profile_checkout(client, name)),
        Some(clean_checkout()),
        "{name} checkout"
    );
}

fn git_base_output(client: &ReposClient, args: &[&str]) -> Vec<u8> {
    let output = fixture_git()
        .arg(format!("--git-dir={}", client.base_git_dir.display()))
        .arg(format!("--work-tree={}", client.home.display()))
        .args(args)
        .env("DOT_GIT_REAL", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("read profile base checkout");
    assert!(
        output.status.success(),
        "profile base checkout: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_checkout_output(checkout: &Path, args: &[&str]) -> Vec<u8> {
    let output = fixture_git()
        .arg("-C")
        .arg(checkout)
        .args(args)
        .env("DOT_GIT_REAL", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("read profile checkout");
    assert!(
        output.status.success(),
        "profile checkout {}: {}",
        checkout.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn base_snapshot(client: &ReposClient) -> CheckoutSnapshot {
    // Compare tracked changes only: that is the Git state profile convergence owns.
    let head = git_base_output(client, &["rev-parse", "HEAD"]);
    let upstream = git_base_output(client, &["rev-parse", "@{upstream}"]);
    CheckoutSnapshot {
        head_at_upstream: head == upstream,
        porcelain: git_base_output(
            client,
            &["status", "--porcelain=v1", "--untracked-files=no"],
        ),
    }
}

fn checkout_snapshot(checkout: &Path) -> Option<CheckoutSnapshot> {
    checkout.join(".git").is_dir().then(|| {
        let head = git_checkout_output(checkout, &["rev-parse", "HEAD"]);
        let upstream = git_checkout_output(checkout, &["rev-parse", "@{upstream}"]);
        CheckoutSnapshot {
            head_at_upstream: head == upstream,
            porcelain: git_checkout_output(
                checkout,
                &["status", "--porcelain=v1", "--untracked-files=no"],
            ),
        }
    })
}

fn profile_checkout(client: &ReposClient, name: &str) -> PathBuf {
    match name {
        "alpha" => client.overlay.clone(),
        "beta" => client.home.join(".dotfiles-beta"),
        _ => panic!("unknown profile fixture checkout: {name}"),
    }
}

fn managed_tree(root: &Path) -> Vec<(String, bool, Vec<u8>)> {
    if !root.exists() {
        return Vec::new();
    }
    let mut tree = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("managed tree directory") {
            let entry = entry.expect("managed tree entry");
            let path = entry.path();
            let kind = std::fs::symlink_metadata(&path).expect("managed tree metadata");
            let relative = path
                .strip_prefix(root)
                .expect("managed tree child")
                .to_string_lossy()
                .into_owned();
            if kind.is_dir() && !kind.file_type().is_symlink() {
                stack.push(path);
            } else if kind.file_type().is_symlink() {
                tree.push((
                    relative,
                    true,
                    std::fs::read_link(path)
                        .expect("managed link target")
                        .into_os_string()
                        .into_encoded_bytes(),
                ));
            } else if kind.is_file() {
                tree.push((relative, false, std::fs::read(path).expect("managed file")));
            }
        }
    }
    tree.sort();
    tree
}

fn normalized_managed_tree(root: &Path, scope: &Path) -> Vec<(String, bool, Vec<u8>)> {
    managed_tree(root)
        .into_iter()
        .map(|(relative, link, bytes)| (relative, link, scrub_scope(&bytes, scope)))
        .collect()
}

#[test]
fn update_native_profile_selection_publishes_the_base_generation() {
    let fixture = NativeUpdateFixture::stage().with_base_profile();
    let output = fixture.rust_dot(&["update", "--quiet"]);
    assert_native_silent(&output, "base profile selection");
    assert_eq!(base_snapshot(&fixture.client), clean_checkout());
    assert_clean_checkout(&fixture.client, "alpha");
    assert_eq!(
        checkout_snapshot(&profile_checkout(&fixture.client, "beta")),
        None
    );
    assert_eq!(
        normalized_managed_tree(
            &fixture.client.home.join(".config/profile"),
            fixture.client.scope.path(),
        ),
        vec![(
            "value".to_string(),
            true,
            b"../../.dotfiles-alpha/home/.config/profile/value".to_vec(),
        )]
    );
    assert_eq!(
        std::fs::read(fixture.client.home.join(".config/profile/value")).unwrap(),
        b"alpha\n"
    );
    let manifest =
        std::fs::read_to_string(fixture.client.home.join(".local/state/dot/overlay-links"))
            .expect("overlay manifest");
    assert!(manifest.contains("alpha"));
    assert!(
        !fixture
            .client
            .home
            .join(".local/state/dot/profile-overlay-lifecycle-v1")
            .exists()
    );
}

#[test]
fn update_native_profile_selector_conflict_preserves_unpublished_state() {
    let fixture = NativeUpdateFixture::stage().with_conflicting_profile_selectors();
    let output = fixture.rust_dot(&["update", "--quiet"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"");
    assert!(
        output
            .stderr
            .starts_with(b"dot: profile: equally specific selectors choose base and dev")
    );
    assert_eq!(base_snapshot(&fixture.client), clean_checkout());
    assert_clean_checkout(&fixture.client, "alpha");
    assert!(
        !fixture
            .client
            .home
            .join(".local/state/dot/overlay-links")
            .exists()
    );
}

#[test]
fn update_native_profile_descriptor_refresh_selects_the_new_overlay() {
    // The base refresh changes alpha's descriptor before it selects beta.  A
    // full-record difference must not make alpha an additions-only pull.
    let fixture = NativeUpdateFixture::stage().with_base_discovered_profile_addition();
    let output = fixture.rust_dot_with_bash_and(&["update", "--quiet"], |cmd| {
        cmd.env("XDG_CONFIG_HOME", fixture.client.home.join(".config"));
    });
    assert_native_silent(&output, "descriptor refresh");
    assert_eq!(
        normalized_managed_tree(
            &fixture.client.home.join(".config/profile"),
            fixture.client.scope.path(),
        ),
        vec![(
            "value".to_string(),
            true,
            b"../../.dotfiles-beta/home/.config/profile/value".to_vec(),
        )]
    );
    assert_eq!(
        std::fs::read(fixture.client.home.join(".config/profile/value")).unwrap(),
        b"beta\n"
    );
    assert_eq!(base_snapshot(&fixture.client), clean_checkout());
    assert_clean_checkout(&fixture.client, "alpha");
    assert_clean_checkout(&fixture.client, "beta");
    assert_eq!(
        std::fs::read(fixture.client.home.join("post-base-pre-sync")).unwrap(),
        b"reconcile"
    );
}

#[test]
fn update_native_profile_retirement_commits_the_selected_generation() {
    let fixture = NativeUpdateFixture::stage().with_profile_retirement();
    assert_native_silent(
        &fixture.rust_dot_with_bash(&["update", "--quiet"]),
        "retirement setup",
    );
    std::fs::write(
        fixture.client.xdg.join("dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndefault_profile=dev\n",
    )
    .expect("switch profile");
    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_native_silent(&output, "retirement");
    assert_eq!(
        std::fs::read(fixture.client.home.join("alpha-retired")).unwrap(),
        b"alpha|0",
        "retirement publishes saved identity without active overlays"
    );
    let ledger = std::fs::read_to_string(
        fixture
            .client
            .home
            .join(".local/state/dot/profile-overlay-lifecycle-v1"),
    )
    .unwrap();
    assert!(!ledger.contains("alpha|"));
    assert_eq!(base_snapshot(&fixture.client), clean_checkout());
    assert_clean_checkout(&fixture.client, "alpha");
    assert_clean_checkout(&fixture.client, "beta");
}

#[test]
fn update_native_profile_rollback_keeps_the_prior_generation() {
    let fixture = NativeUpdateFixture::stage().with_base_profile_rollback();
    let run = || {
        fixture.rust_dot_with(&["update", "--quiet"], |cmd| {
            cmd.env("XDG_CONFIG_HOME", fixture.client.home.join(".config"));
        })
    };
    assert_native_silent(&run(), "rollback setup");
    let target = fixture.client.home.join(".config/profile/value");
    let manifest = fixture.client.home.join(".local/state/dot/overlay-links");
    let manifest_before = std::fs::read(&manifest).unwrap();

    let user = dot::profiles::current_user().expect("current user");
    std::fs::create_dir_all(
        fixture
            .client
            .base_seed
            .join(".config/dot/profile-selectors.d"),
    )
    .expect("base selector directory");
    seed_advance(
        &fixture.client.base_seed,
        ".config/dot/profile-selectors.d/conflict.conf",
        format!("version=1\nuser={user}\nprofile=dev\n").as_bytes(),
    );
    let output = run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"");
    assert!(has_bytes(
        &output.stderr,
        b"equally specific selectors choose dev and base"
    ));
    assert_eq!(std::fs::read(&target).unwrap(), b"overlay\n");
    assert_eq!(std::fs::read(&manifest).unwrap(), manifest_before);
    assert_eq!(base_snapshot(&fixture.client), clean_checkout());
    assert_clean_checkout(&fixture.client, "alpha");
}

/// Normalize the fixture's temporary scope in a process or state contract.
fn scrub_scope(bytes: &[u8], scope: &std::path::Path) -> Vec<u8> {
    String::from_utf8_lossy(bytes)
        .replace(&scope.to_string_lossy().into_owned(), "@SCOPE@")
        .into_bytes()
}

fn has_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|row| row == needle)
}

/// Scrub update elapsed stamps (trailing `0s`, `1s`) after
/// asserting each is sane. A garbage stamp from an unstarted stage clock must
/// still fail loudly. (The suite `(Ns)` marks use the existing
/// [`scrub_elapsed`] instead.)
fn scrub_update_elapsed(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let body_len = line.strip_suffix(b"\n").map_or(line.len(), <[u8]>::len);
        let body = &line[..body_len];
        let completion_prefix = [b"Done in ".as_slice(), b"Done with errors in ".as_slice()]
            .into_iter()
            .find(|prefix| body.starts_with(prefix));
        let range = if let Some(prefix) = completion_prefix {
            let tail = &body[prefix.len()..];
            let digits = tail.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let suffix = &tail[digits..];
            let valid_suffix = suffix == b"s"
                || suffix == b"s. Reload your shell: source ~/.bashrc"
                || suffix == b"s. Reload your shell: source ~/.zshrc";
            (digits > 0 && valid_suffix).then_some((prefix.len(), prefix.len() + digits, None))
        } else if body.starts_with(b"[") {
            let close = body.iter().position(|byte| *byte == b']');
            let valid_prefix = close.is_some_and(|close| {
                let mut counts = body[1..close].split(|byte| *byte == b'/');
                let done = counts.next().unwrap_or_default();
                let total = counts.next().unwrap_or_default();
                !done.is_empty()
                    && done.iter().all(u8::is_ascii_digit)
                    && !total.is_empty()
                    && total.iter().all(u8::is_ascii_digit)
                    && counts.next().is_none()
                    && body.get(close + 1) == Some(&b' ')
            });
            let start = body
                .iter()
                .rposition(|byte| *byte == b' ')
                .map_or(0, |index| index + 1);
            let token = &body[start..];
            token
                .strip_suffix(b"s")
                .filter(|digits| {
                    valid_prefix && !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
                })
                .map(|digits| {
                    let gap_start = body[..start]
                        .iter()
                        .rposition(|byte| *byte != b' ')
                        .map_or(0, |index| index + 1);
                    (start, start + digits.len(), Some(gap_start))
                })
        } else {
            None
        };
        if let Some((start, end, gap_start)) = range {
            let seconds = std::str::from_utf8(&body[start..end])
                .expect("elapsed ASCII digits")
                .parse::<i64>()
                .expect("elapsed digits parse");
            assert!(
                (0..=120).contains(&seconds),
                "elapsed stamp out of sane range: {seconds}s",
            );
            out.extend_from_slice(&body[..gap_start.unwrap_or(start)]);
            if gap_start.is_some() {
                out.push(b' ');
            }
            out.extend_from_slice(b"@ELAPSED@");
            out.extend_from_slice(&body[end..]);
        } else {
            out.extend_from_slice(body);
        }
        if body_len != line.len() {
            out.push(b'\n');
        }
    }
    out
}

/// Normalize per-process worker durations while preserving each result row.
fn scrub_merge_durations(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let body_len = line.strip_suffix(b"\n").map_or(line.len(), <[u8]>::len);
        let body = &line[..body_len];
        let is_result = body.starts_with(b"  ok ") || body.starts_with(b"  warning ");
        let start = body
            .iter()
            .rposition(|byte| *byte == b' ')
            .map_or(0, |index| index + 1);
        let token = &body[start..];
        let number = token
            .strip_suffix(b"ms")
            .or_else(|| token.strip_suffix(b"s"));
        let valid = number.is_some_and(|number| {
            let mut pieces = number.split(|byte| *byte == b'.');
            let whole = pieces.next().unwrap_or_default();
            let fraction = pieces.next();
            !whole.is_empty()
                && whole.iter().all(u8::is_ascii_digit)
                && fraction
                    .is_none_or(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit))
                && pieces.next().is_none()
        });
        if is_result && valid {
            out.extend_from_slice(&body[..start]);
            out.extend_from_slice(b"@ELAPSED@s");
        } else {
            out.extend_from_slice(body);
        }
        if body_len != line.len() {
            out.push(b'\n');
        }
    }
    out
}

#[test]
fn update_duration_normalizers_cover_slow_ci_formats() {
    assert_eq!(
        scrub_update_elapsed(
            b"Done in 10s\nDone with errors in 10s\nDone in 10s. Reload your shell: source ~/.zshrc\n"
        ),
        b"Done in @ELAPSED@s\nDone with errors in @ELAPSED@s\nDone in @ELAPSED@s. Reload your shell: source ~/.zshrc\n"
    );
    assert_eq!(
        scrub_update_elapsed(
            b"[1/5] Repos      changed  3 repos changed, 0 repos current               9s\n\
              [1/5] Repos      changed  3 repos changed, 0 repos current              10s\n"
        ),
        b"[1/5] Repos      changed  3 repos changed, 0 repos current @ELAPSED@s\n\
          [1/5] Repos      changed  3 repos changed, 0 repos current @ELAPSED@s\n"
    );
    assert_eq!(
        scrub_merge_durations(b"  ok Alpha 999ms\n  ok Beta 1.2s\n"),
        b"  ok Alpha @ELAPSED@s\n  ok Beta @ELAPSED@s\n"
    );
    let semantic = b"[hook diagnostic] 10s\nDone in 10s ago\n[1/5] Repos 1 passed 10s ago\n    retry after 1.2s\nSuites: 10 passed\n\xff\n";
    assert_eq!(scrub_update_elapsed(semantic), semantic);
    assert_eq!(scrub_merge_durations(semantic), semantic);
}

#[test]
fn update_native_success_reports_completion_and_commits_state() {
    // The base plus one overlay are current. Pulls are no-ops, so the run exercises the
    // deferred close with real counts, discovery, the link phase,
    // retire, the empty merges close, commit, and normalize.
    let client = stage_repos_client();
    let output = repos_rust_native(&client, &["update"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "update code\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        has_bytes(&output.stdout, b"Reload your shell"),
        "successful update completion: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(output.stderr, b"");
    assert_eq!(base_snapshot(&client), clean_checkout());
    assert_clean_checkout(&client, "alpha");
    assert!(!client.home.join(".local/state/dot/overlay-links").exists());
}

#[test]
fn update_native_failure_reports_errors_and_restores_state() {
    // A staged client has a broken base origin: the base
    // pull fails, so the run exercises the failed deferred close
    // with real counts, the generation restore, the frozen
    // preservation rows, and the skipped-inputs close. The dead
    // target must EXIST: client selection canonicalizes the origin
    // with `realpath`, and BSD `realpath` (macOS) rejects missing
    // paths that GNU tolerates — an existing non-repo directory
    // fails the fetch identically everywhere instead.
    let break_origin = |client: &ReposClient| {
        let dead = client.scope.path().join("dead-origin");
        std::fs::create_dir_all(&dead).expect("dead origin dir");
        repos_git(
            &client.base_git_dir,
            &[
                "config",
                "remote.origin.url",
                &format!("file://{}", dead.display()),
            ],
        );
    };
    let fixture = NativeUpdateFixture::stage()
        .with_merge(b"merge() { printf 'ran\n' >\"$HOME/.failed-sync-hook\"; }\n");
    let client = &fixture.client;
    break_origin(client);
    let output = repos_rust_native(client, &["update"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "update must fail\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        has_bytes(&output.stdout, b"Done with errors"),
        "failed completion: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(has_bytes(&output.stderr, b"fatal:"));
    assert_eq!(
        std::fs::read(client.home.join("tracked.txt")).unwrap(),
        b"v1\n"
    );
    assert_eq!(base_snapshot(client), clean_checkout());
    assert_clean_checkout(client, "alpha");
    assert!(
        !client.home.join(".failed-sync-hook").exists(),
        "repository failure must stop before newly eligible merge hooks"
    );
}

/// Write a launcher-shaped `git` at `dir/git` that records each call in
/// `log`, optionally exports `GIT_DIR` (as a dotfiles launcher does when the
/// target is not a repository), and then runs the real Git.
fn logging_git_launcher(dir: &Path, log: &Path, git_dir: Option<&Path>) {
    std::fs::create_dir_all(dir).expect("launcher dir");
    let export = git_dir
        .map(|dir| format!("GIT_DIR='{}'\nexport GIT_DIR\n", dir.display()))
        .unwrap_or_default();
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\n{export}exec '{real}' \"$@\"\n",
        log = log.display(),
        real = real_tool("git").display(),
    );
    let launcher = dir.join("git");
    dot_test_support::install_fixture_executable(&launcher, script, 0o755)
        .expect("install launcher");
}

/// The revision this test binary was built from, which the re-exec guard
/// must observe through whichever Git the engine selects.
///
/// This reads the real checkout, so it binds `safe.directory` on the
/// command line the way the engine's own source Git does: CI containers
/// otherwise trust a host-owned mount only through the host's global
/// config, which the fixture isolation hides.
fn checkout_revision() -> String {
    let root = env!("CARGO_MANIFEST_DIR");
    let output = dot_test_support::git()
        .arg("-c")
        .arg(format!("safe.directory={root}"))
        .args(["-C", root, "rev-parse", "HEAD"])
        .output()
        .expect("checkout revision");
    assert!(output.status.success(), "checkout revision");
    String::from_utf8(output.stdout)
        .expect("utf-8 revision")
        .trim()
        .to_string()
}

#[test]
fn engine_git_skips_launcher_under_home() {
    // A client-provided launcher first on PATH used to answer the engine's
    // revision probe, and one that exports GIT_DIR answered it from the
    // wrong repository. The guard must see the checkout's own revision
    // without running the launcher at all.
    let scope = TempDir::new_exec("engine-git-launcher").expect("scope");
    let home = scope.path().join("home");
    let launcher_dir = home.join(".local/bin");
    let log = scope.path().join("launcher.log");
    let decoy = scope.path().join("decoy.git");
    logging_git_launcher(&launcher_dir, &log, Some(&decoy));
    let mut path = launcher_dir.into_os_string();
    path.push(":");
    path.push(fixture_path());
    let output = bin()
        .env_clear()
        .env("HOME", &home)
        .env("PATH", path)
        .env("DOT_REEXEC_EXPECTED_REVISION", checkout_revision())
        .arg("version")
        .output()
        .expect("run dot version");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !log.exists(),
        "launcher ran: {:?}",
        std::fs::read_to_string(&log)
    );
}

#[test]
fn engine_git_falls_back_to_home_git_when_no_host_git_exists() {
    // A host whose only Git lives under HOME keeps working through PATH.
    let scope = TempDir::new_exec("engine-git-home-only").expect("scope");
    let home = scope.path().join("home");
    let launcher_dir = home.join(".local/bin");
    let log = scope.path().join("launcher.log");
    logging_git_launcher(&launcher_dir, &log, None);
    let output = bin()
        .env_clear()
        .env("HOME", &home)
        .env("PATH", &launcher_dir)
        .env("DOT_REEXEC_EXPECTED_REVISION", checkout_revision())
        .arg("version")
        .output()
        .expect("run dot version");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = std::fs::read_to_string(&log).expect("launcher log");
    assert!(calls.contains("rev-parse HEAD"), "calls: {calls}");
}

#[test]
fn update_never_runs_a_git_launcher_under_home() {
    // A client-provided launcher first on PATH must not run for any engine
    // Git child, on any thread: dispatcher probes, overlay pull workers,
    // link preparation, and merge-hook workers validating an
    // overlay-provided hook against its checkout.
    let fixture = NativeUpdateFixture::stage()
        .with_merge(b"merge() { printf base >\"$HOME/base-merged\"; }\n");
    let seed = &fixture.client.overlay_seed;
    std::fs::create_dir_all(seed.join("home/extensions/merge-hooks.d")).expect("overlay hooks");
    seed_advance(
        seed,
        "home/extensions/merge-hooks.d/20-overlay.sh",
        b"merge() { printf overlay >\"$HOME/overlay-merged\"; }\n",
    );
    let launcher_dir = fixture.client.home.join(".local/bin");
    let log = fixture.client.scope.path().join("launcher.log");
    logging_git_launcher(&launcher_dir, &log, None);
    let mut path = launcher_dir.into_os_string();
    path.push(":");
    path.push(fixture_path());
    // One merge job: the base hook's completion clears the probe caches,
    // so the overlay hook's trust check must spawn Git on its worker thread
    // instead of reusing the dispatcher's cached answer.
    let output = fixture.rust_dot_with_bash_and(&["update", "--quiet"], |cmd| {
        cmd.env("PATH", &path).env("DOT_MERGE_JOBS", "1");
    });
    assert_native_silent(&output, "update with a HOME git launcher");
    for (marker, body) in [("base-merged", "base"), ("overlay-merged", "overlay")] {
        assert_eq!(
            std::fs::read_to_string(fixture.client.home.join(marker)).expect(marker),
            body,
            "{marker} hook ran"
        );
    }
    assert!(
        !log.exists(),
        "launcher ran: {:?}",
        std::fs::read_to_string(&log)
    );
}

#[test]
fn update_help_prints_usage_without_converging() {
    // `dot update --help` used to fall through the leading-flag parser and
    // run a full update. Every spelling must print usage and touch nothing:
    // no merge hook, no pull of the pushed base change.
    let fixture =
        NativeUpdateFixture::stage().with_merge(b"merge() { printf ran >\"$HOME/merge-ran\"; }\n");
    seed_advance(&fixture.client.base_seed, "tracked.txt", b"v2\n");
    for argv in [
        &["update", "--help"][..],
        &["pull", "-h"],
        &["update", "-f", "--help"],
        &["update", "--cron", "extra", "-h"],
    ] {
        let output = fixture.rust_dot_with_bash(argv);
        assert_eq!(output.status.code(), Some(0), "{argv:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            dot::update::USAGE,
            "{argv:?}"
        );
        assert!(output.stderr.is_empty(), "{argv:?}: {:?}", output.stderr);
        assert!(
            !fixture.client.home.join("merge-ran").exists(),
            "{argv:?} ran a merge hook"
        );
        assert_eq!(
            std::fs::read(fixture.client.home.join("tracked.txt")).expect("tracked file"),
            b"v1\n",
            "{argv:?} pulled the base repository"
        );
    }
    // Control: the same fixture does converge without help.
    let output = fixture.rust_dot_with_bash(&["update", "--quiet"]);
    assert_native_silent(&output, "update after help");
    assert!(fixture.client.home.join("merge-ran").exists());
    assert_eq!(
        std::fs::read(fixture.client.home.join("tracked.txt")).expect("tracked file"),
        b"v2\n"
    );
}

/// A converged client with two Git overlays: `team` (optional) and `mine`.
/// Both ship a file for the hook that joins `~/.rules.d/*` into
/// `~/rules.txt`, the way a real config hook builds one file from all
/// overlays. `team` also covers `shared.txt`, which the base tracks.
#[cfg(unix)]
struct SourceClient {
    base: TempDir,
    scope: TempDir,
    home: TempDir,
    state: TempDir,
    team_origin: PathBuf,
    team_seed: PathBuf,
}

#[cfg(unix)]
impl SourceClient {
    const TEAM_LINKS: [&'static str; 3] = [".rules.d/20-team", "deep/er/team.txt", "shared.txt"];

    fn new(label: &str) -> Self {
        let scope = TempDir::new(&format!("{label}-overlays")).expect("overlay origins");
        let (team_origin, team_seed, _) = seed_bare_origin(scope.path(), "team");
        let (mine_origin, mine_seed, _) = seed_bare_origin(scope.path(), "mine");
        for dir in ["home/.rules.d", "home/deep/er"] {
            std::fs::create_dir_all(team_seed.join(dir)).expect("team home");
        }
        for (file, body) in [
            ("home/.rules.d/20-team", "team rule\n"),
            ("home/deep/er/team.txt", "team\n"),
            ("home/shared.txt", "from team\n"),
        ] {
            seed_advance(&team_seed, file, body.as_bytes());
        }
        std::fs::create_dir_all(mine_seed.join("home/.rules.d")).expect("mine home");
        seed_advance(&mine_seed, "home/.rules.d/30-mine", b"my rule\n");
        let team = format!("url=file://{}\noptional=true\n", team_origin.display());
        let mine = format!("url=file://{}\n", mine_origin.display());
        let (base, home, state) = client_pulling(
            label,
            &[
                (
                    ".config/dot/config",
                    b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\n",
                ),
                (
                    "extensions/merge-hooks.d/10-rules.sh",
                    b"merge() { cat \"$HOME\"/.rules.d/* >\"$HOME/rules.txt\"; }\n",
                ),
                (".rules.d/10-base", b"base rule\n"),
                ("shared.txt", b"from base\n"),
                (".config/dot/overlays.d/20-team.conf", team.as_bytes()),
                (".config/dot/overlays.d/30-mine.conf", mine.as_bytes()),
            ],
        );
        let client = Self {
            base,
            scope,
            home,
            state,
            team_origin,
            team_seed,
        };
        client.assert_clean("first update");
        client.assert_kept("first update");
        client
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.home.path().join(rel)
    }

    fn checkout(&self) -> PathBuf {
        self.path(".dotfiles-team")
    }

    /// Take the remote away, as when the network or the access is gone.
    fn hide_remote(&self) {
        std::fs::rename(&self.team_origin, self.scope.path().join("hidden.git"))
            .expect("hide the remote");
    }

    fn show_remote(&self) {
        std::fs::rename(self.scope.path().join("hidden.git"), &self.team_origin)
            .expect("show the remote");
    }

    fn links(&self) -> Vec<&'static str> {
        Self::TEAM_LINKS
            .into_iter()
            .filter(|rel| {
                std::fs::read_link(self.path(rel))
                    .is_ok_and(|target| target.to_string_lossy().contains(".dotfiles-team/home/"))
            })
            .collect()
    }

    fn rules(&self) -> String {
        std::fs::read_to_string(self.path("rules.txt")).expect("the hook's file")
    }

    /// The overlay's links and its part of the generated file are there.
    fn assert_kept(&self, label: &str) {
        assert_eq!(self.links(), Self::TEAM_LINKS, "{label}: links");
        self.assert_generated(label);
    }

    fn assert_generated(&self, label: &str) {
        assert_eq!(
            self.rules(),
            "base rule\nteam rule\nmy rule\n",
            "{label}: generated file"
        );
    }

    /// The overlay is gone from the home, and the base file is back.
    fn assert_removed(&self, label: &str) {
        assert!(self.links().is_empty(), "{label}: {:?}", self.links());
        assert_eq!(self.rules(), "base rule\nmy rule\n", "{label}");
        assert_eq!(
            std::fs::read_to_string(self.path("shared.txt")).expect("base file"),
            "from base\n",
            "{label}"
        );
    }

    fn assert_clean(&self, label: &str) {
        let (code, stderr, outcome) = cron_update(&self.home, &self.state);
        assert_eq!(code, Some(0), "{label}: {stderr}");
        assert_eq!(stderr, "", "{label}");
        assert_eq!(outcome, "ok update", "{label}");
    }

    /// The update keeps every link that hides nothing, names the overlay
    /// once per state, and is not clean. A base file it covered is back: that
    /// is more use than a link to nowhere.
    fn assert_held(&self, label: &str, first: bool) {
        let (code, stderr, outcome) = cron_update(&self.home, &self.state);
        let covers = std::fs::metadata(self.checkout().join("home/shared.txt")).is_ok();
        let (links, shared) = if covers {
            (&Self::TEAM_LINKS[..], "from team\n")
        } else {
            (&Self::TEAM_LINKS[..2], "from base\n")
        };
        assert_eq!(self.links(), links, "{label}: links");
        self.assert_generated(label);
        assert_eq!(
            std::fs::read_to_string(self.path("shared.txt")).expect("shared file"),
            shared,
            "{label}"
        );
        assert_eq!(code, Some(1), "{label}: {stderr}");
        assert_eq!(
            stderr.matches("warning: team overlay ").count(),
            usize::from(first),
            "{label}: {stderr}"
        );
        assert_eq!(
            stderr.lines().count(),
            usize::from(first),
            "{label}: {stderr}"
        );
        assert!(
            outcome.starts_with("degraded update repos:team"),
            "{label}: {outcome}"
        );
    }
}

#[cfg(unix)]
#[test]
fn update_keeps_an_overlay_whose_checkout_is_gone_and_remote_unreachable() {
    let client = SourceClient::new("cli-gone-checkout");
    client.hide_remote();
    std::fs::rename(client.checkout(), client.scope.path().join("away")).expect("lose checkout");
    client.assert_held("checkout gone", true);
    client.assert_held("checkout still gone", false);
    client.show_remote();
    client.assert_clean("remote back");
    client.assert_kept("remote back");
}

#[cfg(unix)]
#[test]
fn update_keeps_an_overlay_whose_home_folder_is_gone() {
    // Each way to lose it: nothing there, a file, a link elsewhere, and an
    // empty folder (a mount that is not mounted).
    type Replace = fn(&Path, &Path);
    let cases: [(&str, Replace); 4] = [
        ("missing", |_, _| {}),
        ("file", |home, _| std::fs::write(home, "").expect("file")),
        ("link", |home, away| {
            std::os::unix::fs::symlink(away, home).expect("link");
        }),
        ("empty", |home, _| {
            std::fs::create_dir(home).expect("empty folder");
        }),
    ];
    let client = SourceClient::new("cli-gone-home");
    let home = client.checkout().join("home");
    let away = client.scope.path().join("away");
    for (label, replace) in cases {
        std::fs::rename(&home, &away).expect("lose the folder");
        replace(&home, &away);
        client.assert_held(label, true);
        match std::fs::symlink_metadata(&home) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir(&home).expect("empty folder"),
            Ok(_) => std::fs::remove_file(&home).expect("replacement"),
            Err(_) => {}
        }
        std::fs::rename(&away, &home).expect("folder back");
        client.assert_clean(label);
        client.assert_kept(label);
    }
}

#[cfg(unix)]
#[test]
fn update_converges_other_overlays_beside_one_it_cannot_read() {
    let client = SourceClient::new("cli-beside-unreadable");
    client.hide_remote();
    let away = client.scope.path().join("away");
    std::fs::rename(client.checkout(), &away).expect("lose checkout");
    let mine = client.scope.path().join("mine-seed");
    seed_advance(&mine, "home/new.txt", b"new\n");
    client.assert_held("another one gains a file", true);
    assert_eq!(
        std::fs::read_to_string(client.path("new.txt")).expect("new link"),
        "new\n"
    );

    // The base changes the file the overlay covers, and both survive.
    let base = client.base.path().join("dotfiles-seed");
    seed_advance(&base, "shared.txt", b"new base\n");
    let (code, stderr, _) = cron_update(&client.home, &client.state);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(client.path("shared.txt")).expect("base file"),
        "new base\n"
    );
    std::fs::rename(&away, client.checkout()).expect("checkout back");
    client.show_remote();
    client.assert_clean("checkout back");
    client.assert_kept("checkout back");

    // Deselecting another overlay still removes its links.
    std::fs::rename(client.checkout(), &away).expect("lose checkout again");
    client.hide_remote();
    std::fs::remove_file(client.path(".config/dot/overlays.d/30-mine.conf")).expect("deselect");
    let output = init_bin(&client.home, &client.state)
        .args(["update", "--quiet"])
        .output()
        .expect("update");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(std::fs::symlink_metadata(client.path("new.txt")).is_err());
    assert_eq!(client.links(), &SourceClient::TEAM_LINKS[..2]);
}

#[cfg(unix)]
#[test]
fn update_keeps_the_owner_of_a_shared_file_it_can_still_read() {
    // SAFETY: geteuid has no arguments and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return; // root reads everything
    }
    let client = SourceClient::new("cli-shared-owner");
    let mine = client.scope.path().join("mine-seed");
    std::fs::create_dir_all(mine.join("home/locked")).expect("mine folder");
    seed_advance(&mine, "home/shared.txt", b"from mine\n");
    seed_advance(&mine, "home/locked/file", b"mine\n");
    client.assert_clean("mine covers it too");
    let folder = client.path(".dotfiles-mine/home/locked");
    seal(&folder, 0o000);
    let (code, stderr, _) = cron_update(&client.home, &client.state);
    let shared = std::fs::read_to_string(client.path("shared.txt"));
    let locked = std::fs::read_link(client.path("locked/file"));
    seal(&folder, 0o755);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("warning: mine overlay "), "{stderr}");
    assert_eq!(shared.expect("shared file"), "from mine\n");
    assert!(locked.is_ok(), "the unreadable file's link");
}

#[cfg(unix)]
#[test]
fn update_keeps_reporting_an_overlay_that_only_covers_base_files() {
    // Its last link gives way to the base file, and still it is installed.
    let client = SourceClient::new("cli-only-covers");
    for file in ["home/.rules.d/20-team", "home/deep/er/team.txt"] {
        repos_git(&client.team_seed, &["rm", "-q", file]);
    }
    repos_git(
        &client.team_seed,
        &["commit", "-qm", "only the shared file"],
    );
    repos_git(&client.team_seed, &["push", "-q", "origin", "HEAD"]);
    client.assert_clean("one file left");
    assert_eq!(client.links(), ["shared.txt"]);
    let away = client.scope.path().join("away");
    std::fs::rename(client.checkout(), &away).expect("lose checkout");
    client.hide_remote();
    for run in ["first", "second", "third"] {
        let (code, stderr, outcome) = cron_update(&client.home, &client.state);
        assert_eq!(code, Some(1), "{run}: {stderr}");
        assert!(
            outcome.starts_with("degraded update repos:team"),
            "{outcome}"
        );
        assert_eq!(
            std::fs::read_to_string(client.path("shared.txt")).expect("base file"),
            "from base\n",
            "{run}"
        );
    }
    std::fs::rename(&away, client.checkout()).expect("checkout back");
    client.show_remote();
    client.assert_clean("checkout back");
    assert_eq!(client.links(), ["shared.txt"]);
}

#[cfg(unix)]
#[test]
fn update_keeps_all_links_when_it_cannot_read_a_descriptor() {
    // SAFETY: geteuid has no arguments and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return; // root reads everything
    }
    let client = SourceClient::new("cli-unreadable-descriptor");
    let folder = client.path(".config/dot/overlays.d");
    for (path, sealed, open) in [
        (folder.join("20-team.conf"), 0o000, 0o644),
        (folder.clone(), 0o600, 0o755),
    ] {
        seal(&path, sealed);
        let output = init_bin(&client.home, &client.state)
            .args(["update", "--quiet"])
            .output()
            .expect("update");
        seal(&path, open);
        assert_eq!(output.status.code(), Some(1), "{sealed:o}: {output:?}");
        assert!(!output.stderr.is_empty(), "{sealed:o}: says why");
        client.assert_kept("descriptor unreadable");
        client.assert_clean("readable again");
    }
    // The folder is a link, and what it names is away.
    std::fs::rename(&folder, client.path("descriptors")).expect("move descriptors");
    std::os::unix::fs::symlink("../../nowhere", &folder).expect("dangling folder");
    let output = init_bin(&client.home, &client.state)
        .args(["update", "--quiet"])
        .output()
        .expect("update");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    client.assert_kept("descriptors away");
}

#[cfg(unix)]
#[test]
fn update_keeps_an_overlay_that_only_a_profile_selects() {
    let client = SourceClient::new("cli-profile-unreadable");
    let base = client.base.path().join("dotfiles-seed");
    std::fs::create_dir_all(base.join(".config/dot/profiles.d")).expect("profiles");
    for (file, body) in [
        ("base", "version=1\noverlays=mine\n"),
        ("full", "version=1\nprofiles=base\noverlays=team\n"),
    ] {
        let file = format!(".config/dot/profiles.d/{file}.conf");
        seed_advance(&base, &file, body.as_bytes());
    }
    seed_advance(
        &base,
        ".config/dot/config",
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndefault_profile=full\n",
    );
    client.assert_clean("profiles");
    client.assert_kept("profiles");

    let folder = client.path(".config/dot/overlays.d");
    // SAFETY: geteuid has no arguments and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        seal(&folder, 0o000);
        let output = init_bin(&client.home, &client.state)
            .args(["update", "--quiet"])
            .output()
            .expect("update");
        seal(&folder, 0o755);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains("cannot read overlay descriptors"),
            "{stderr}"
        );
        client.assert_kept("descriptors unreadable");
    }

    client.hide_remote();
    std::fs::rename(client.checkout(), client.scope.path().join("away")).expect("lose checkout");
    client.assert_held("checkout gone", true);
    client.show_remote();
    client.assert_clean("remote back");
    client.assert_kept("remote back");
}

#[cfg(unix)]
#[test]
fn update_fails_when_a_required_overlay_of_a_profile_cannot_be_cloned() {
    // The second pull decides here, not the one for `base`.
    let client = SourceClient::new("cli-profile-required-gone");
    let base = client.base.path().join("dotfiles-seed");
    std::fs::create_dir_all(base.join(".config/dot/profiles.d")).expect("profiles");
    for (file, body) in [
        ("base", "version=1\noverlays=team\n"),
        ("full", "version=1\nprofiles=base\noverlays=mine\n"),
    ] {
        let file = format!(".config/dot/profiles.d/{file}.conf");
        seed_advance(&base, &file, body.as_bytes());
    }
    seed_advance(
        &base,
        ".config/dot/config",
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndefault_profile=full\n",
    );
    client.assert_clean("profiles");
    let scope = client.scope.path();
    std::fs::rename(scope.join("mine.git"), scope.join("mine-away.git")).expect("hide mine");
    std::fs::rename(client.path(".dotfiles-mine"), scope.join("away")).expect("lose checkout");
    let (code, stderr, outcome) = cron_update(&client.home, &client.state);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(outcome.starts_with("fail update repos:mine"), "{outcome}");
    assert!(stderr.contains("warning: mine overlay "), "{stderr}");
    client.assert_kept("required overlay gone");
}

#[cfg(unix)]
#[test]
fn update_warns_about_a_second_overlay_beside_a_known_one() {
    let client = SourceClient::new("cli-second-unreadable");
    client.hide_remote();
    std::fs::rename(client.checkout(), client.scope.path().join("away")).expect("lose checkout");
    client.assert_held("first", true);
    let home = client.path(".dotfiles-mine/home");
    std::fs::rename(&home, client.scope.path().join("mine-home")).expect("lose the folder");
    for (run, lines) in [("second", 1), ("both known", 0)] {
        let (code, stderr, _) = cron_update(&client.home, &client.state);
        assert_eq!(code, Some(1), "{run}: {stderr}");
        assert_eq!(stderr.lines().count(), lines, "{run}: {stderr}");
        assert_eq!(stderr.matches("mine overlay ").count(), lines, "{run}");
    }
    client.assert_generated("both away");
}

#[cfg(unix)]
#[test]
fn update_keeps_links_that_only_the_old_manifest_place_records() {
    let client = SourceClient::new("cli-legacy-manifest");
    let legacy = client.path(".local/state/dot/overlay-links");
    std::fs::create_dir_all(legacy.parent().expect("parent")).expect("legacy folder");
    std::fs::rename(client.state.path().join("dot/overlay-links"), &legacy).expect("move");
    client.hide_remote();
    std::fs::rename(client.checkout(), client.scope.path().join("away")).expect("lose checkout");
    client.assert_held("legacy manifest", true);
    client.assert_held("adopted manifest", false);
}

#[cfg(unix)]
#[test]
fn update_gets_past_a_descriptor_that_another_overlay_dropped() {
    // `team` ships the descriptor of `extra`, then renames it. The old link
    // leads nowhere until the link phase removes it, so it must not stop the
    // run before that.
    let client = SourceClient::new("cli-shipped-descriptor");
    let (extra, extra_seed, _) = seed_bare_origin(client.scope.path(), "extra");
    std::fs::create_dir_all(extra_seed.join("home")).expect("extra home");
    seed_advance(&extra_seed, "home/extra.txt", b"extra\n");
    let descriptors = "home/.config/dot/overlays.d";
    std::fs::create_dir_all(client.team_seed.join(descriptors)).expect("descriptors");
    let body = format!("url=file://{}\n", extra.display());
    let old = format!("{descriptors}/40-extra.conf");
    seed_advance(&client.team_seed, &old, body.as_bytes());
    client.assert_clean("links the descriptor");
    client.assert_clean("activates the overlay");
    assert!(client.path("extra.txt").exists());

    let new = format!("{descriptors}/45-extra.conf");
    repos_git(&client.team_seed, &["mv", &old, &new]);
    repos_git(&client.team_seed, &["commit", "-qm", "rename"]);
    repos_git(&client.team_seed, &["push", "-q", "origin", "HEAD"]);
    client.assert_clean("renamed");
    client.assert_clean("settled");
    assert!(client.path("extra.txt").exists());

    // Its checkout is gone, the remote is not: cloned again.
    std::fs::rename(client.checkout(), client.scope.path().join("away")).expect("lose checkout");
    client.assert_clean("cloned again");
    client.assert_clean("settled again");
    client.assert_kept("cloned again");
    assert!(client.path("extra.txt").exists());
}

#[cfg(unix)]
#[test]
fn update_stops_keeping_an_overlay_once_its_links_are_deleted() {
    let client = SourceClient::new("cli-given-up");
    client.hide_remote();
    std::fs::rename(client.checkout(), client.scope.path().join("away")).expect("lose checkout");
    client.assert_held("checkout gone", true);
    for rel in client.links() {
        std::fs::remove_file(client.path(rel)).expect("delete link");
    }
    client.assert_clean("given up");
    client.assert_removed("given up");
}

#[cfg(unix)]
#[test]
fn a_failed_repository_outranks_an_overlay_that_cannot_be_read() {
    let client = SourceClient::new("cli-unreadable-and-failed");
    client.hide_remote();
    std::fs::rename(client.checkout(), client.scope.path().join("away")).expect("lose checkout");
    let mine = client.scope.path().join("mine.git");
    std::fs::rename(&mine, client.scope.path().join("mine-away.git")).expect("hide mine");
    let (code, stderr, outcome) = cron_update(&client.home, &client.state);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(outcome.starts_with("fail update repos:mine"), "{outcome}");
    assert!(stderr.contains("warning: team overlay "), "{stderr}");
    assert_eq!(client.links(), &SourceClient::TEAM_LINKS[..2]);
}

#[cfg(unix)]
#[test]
fn update_names_a_required_overlay_whose_checkout_is_gone() {
    // Its failed clone fails the run; under cron the warning is the only line
    // that says what is wrong.
    let client = SourceClient::new("cli-required-gone");
    let scope = client.scope.path();
    std::fs::rename(scope.join("mine.git"), scope.join("mine-away.git")).expect("hide mine");
    std::fs::rename(client.path(".dotfiles-mine"), scope.join("away")).expect("lose checkout");
    for (run, lines) in [("first", 1), ("second", 0)] {
        let (code, stderr, outcome) = cron_update(&client.home, &client.state);
        assert_eq!(code, Some(1), "{run}: {stderr}");
        assert_eq!(stderr.lines().count(), lines, "{run}: {stderr}");
        let named = stderr
            .matches("warning: mine overlay checkout is missing")
            .count();
        assert_eq!(named, lines, "{run}: {stderr}");
        assert!(outcome.starts_with("fail update repos:mine"), "{outcome}");
        assert!(std::fs::read_link(client.path(".rules.d/30-mine")).is_ok());
        assert_eq!(client.links(), SourceClient::TEAM_LINKS, "{run}");
    }
}

#[cfg(unix)]
#[test]
fn update_holds_the_set_when_a_base_overlay_cannot_be_read() {
    // `team` carries the selector that brings `mine` in. While it is away,
    // nobody knows whether `mine` is still wanted, so it stays too.
    let client = SourceClient::new("cli-base-unreadable");
    let base = client.base.path().join("dotfiles-seed");
    std::fs::create_dir_all(base.join(".config/dot/profiles.d")).expect("profiles");
    seed_advance(
        &base,
        ".config/dot/profiles.d/base.conf",
        b"version=1\noverlays=team\n",
    );
    seed_advance(
        &base,
        ".config/dot/profiles.d/full.conf",
        b"version=1\nprofiles=base\noverlays=mine\n",
    );
    std::fs::create_dir_all(client.team_seed.join("dot/profile-selectors.d")).expect("selectors");
    let user = dot::profiles::current_user().expect("user");
    seed_advance(
        &client.team_seed,
        "dot/profile-selectors.d/10-full.conf",
        format!("version=1\nuser={user}\nprofile=full\n").as_bytes(),
    );
    client.assert_clean("profiles");
    client.assert_kept("profiles");
    client.hide_remote();
    std::fs::rename(client.checkout(), client.scope.path().join("away")).expect("lose checkout");
    client.assert_held("base overlay gone", true);
    client.assert_held("base overlay still gone", false);
    assert!(
        client.path(".rules.d/30-mine").exists(),
        "mine stays linked"
    );
    let doctor = init_bin(&client.home, &client.state)
        .arg("doctor")
        .output()
        .expect("doctor");
    let text = String::from_utf8_lossy(&doctor.stdout);
    assert!(
        text.contains("not checked while a base overlay is unavailable"),
        "{text}"
    );
    assert!(!text.contains("is not active"), "{text}");
    client.show_remote();
    client.assert_clean("base overlay back");
    client.assert_kept("base overlay back");
}

#[cfg(unix)]
#[test]
fn update_keeps_all_links_when_it_cannot_list_the_descriptors() {
    // SAFETY: geteuid has no arguments and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return; // root reads everything
    }
    let client = SourceClient::new("cli-unreadable-descriptors");
    for folder in [".config/dot/overlays.d", ".config/dot"] {
        let sealed = client.path(folder);
        seal(&sealed, 0o000);
        let output = init_bin(&client.home, &client.state)
            .args(["update", "--quiet"])
            .output()
            .expect("update");
        seal(&sealed, 0o755);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{folder}: {stderr}");
        assert!(
            stderr.contains("cannot read overlay descriptors"),
            "{folder}: {stderr}"
        );
        client.assert_kept(folder);
        client.assert_clean("readable again");
    }
}

#[cfg(unix)]
#[test]
fn doctor_names_an_overlay_it_cannot_read_and_keeps_quiet_about_its_links() {
    let client = SourceClient::new("cli-doctor-unreadable");
    let report = |client: &SourceClient| {
        let output = init_bin(&client.home, &client.state)
            .arg("doctor")
            .output()
            .expect("doctor");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let row = "team: unavailable; its installed links are kept";
    let text = report(&client);
    assert!(!text.contains(row), "{text}");
    assert!(text.contains("✓ overlay symlinks healthy"), "{text}");
    let (home, away) = (client.checkout().join("home"), client.checkout().join("x"));
    std::fs::rename(&home, &away).expect("lose the folder");
    let text = report(&client);
    assert!(text.contains(row), "{text}");
    assert!(!text.contains("dangling"), "{text}");
    assert!(text.contains("✓ other overlay symlinks healthy"), "{text}");
    std::fs::rename(&away, &home).expect("folder back");
    std::fs::rename(client.checkout(), client.scope.path().join("away")).expect("lose checkout");
    let text = report(&client);
    assert!(text.contains(row), "{text}");
    assert!(!text.contains("dangling"), "{text}");
    assert!(text.contains("✓ other overlay symlinks healthy"), "{text}");
}

#[cfg(unix)]
#[test]
fn update_keeps_an_overlay_with_a_folder_it_cannot_read() {
    // SAFETY: geteuid has no arguments and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return; // root reads everything
    }
    let client = SourceClient::new("cli-unreadable");
    for folder in ["home", "home/deep"] {
        let folder = client.checkout().join(folder);
        seal(&folder, 0o000);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            client.assert_held(&format!("{} unreadable", folder.display()), true);
        }));
        seal(&folder, 0o755);
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
        client.assert_clean("readable again");
        client.assert_kept("readable again");
    }
}

#[cfg(unix)]
#[test]
fn update_still_removes_what_an_overlay_no_longer_provides() {
    // Deselected while its checkout is gone: nobody wants these links.
    let client = SourceClient::new("cli-deselected");
    client.hide_remote();
    std::fs::rename(client.checkout(), client.scope.path().join("away")).expect("lose checkout");
    std::fs::remove_file(client.path(".config/dot/overlays.d/20-team.conf")).expect("deselect");
    let output = init_bin(&client.home, &client.state)
        .args(["update", "--quiet"])
        .output()
        .expect("update");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    client.assert_removed("deselected");

    // One file removed upstream, then every file.
    let client = SourceClient::new("cli-dropped-files");
    repos_git(&client.team_seed, &["rm", "-q", "home/deep/er/team.txt"]);
    repos_git(&client.team_seed, &["commit", "-qm", "drop one"]);
    repos_git(&client.team_seed, &["push", "-q", "origin", "HEAD"]);
    client.assert_clean("one file dropped");
    assert_eq!(client.links(), [".rules.d/20-team", "shared.txt"]);
    repos_git(&client.team_seed, &["rm", "-rq", "home"]);
    repos_git(&client.team_seed, &["commit", "-qm", "drop all"]);
    repos_git(&client.team_seed, &["push", "-q", "origin", "HEAD"]);
    client.assert_clean("all files dropped");
    client.assert_removed("all files dropped");
    client.assert_clean("nothing left to do");
}

#[cfg(unix)]
#[test]
fn update_stays_quiet_about_an_optional_overlay_that_was_never_installed() {
    let (_scope, home, state) = client_pulling(
        "cli-never-installed",
        &[(
            ".config/dot/overlays.d/20-team.conf",
            b"url=file:///nonexistent/dot-test-optional.git\noptional=true\n",
        )],
    );
    for run in ["first", "second"] {
        let (code, stderr, outcome) = cron_update(&home, &state);
        assert_eq!(code, Some(0), "{run}: {stderr}");
        assert_eq!(stderr, "", "{run}");
        assert_eq!(outcome, "ok update", "{run}");
    }
}
