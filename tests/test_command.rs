//! End-to-end native cutover tests. Every provider fixture poisons all shell
//! test-engine stages, so successful output cannot come from the old adapter.
#[path = "support/test_fixture.rs"]
mod fixture;
use fixture::{Fixture, success};
use std::collections::BTreeMap;

#[test]
fn native_suites_do_not_inherit_shell_startup_files() {
    for variable in ["BASH_ENV", "ENV"] {
        let f = Fixture::new();
        let startup = f.home.join("startup.sh");
        std::fs::write(&startup, "if [[ ${DOT_TEST:-} == 1 ]]; then\n  touch \"$HOME/startup-ran\"\n  export PATH=/unexpected:$PATH\nfi\n").unwrap();
        f.suite("startup", "[[ ! -v BASH_ENV && ! -v ENV ]] || exit 21\n[[ ${PATH%%:*} == \"$HOME/.local/bin\" ]] || exit 22\nprintf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"");
        let output = fixture::finish(f.command(&[]).env(variable, &startup).spawn().unwrap());
        success(&output);
        assert!(!f.home.join("startup-ran").exists(), "{variable} executed");
    }
}

#[test]
fn native_suites_can_explicitly_enable_child_startup_files() {
    let f = Fixture::new();
    std::fs::write(
        f.home.join("startup.sh"),
        "touch \"$HOME/child-startup-ran\"\n",
    )
    .unwrap();
    f.suite("startup", "BASH_ENV=\"$HOME/startup.sh\" bash -c ':'\n[[ -f $HOME/child-startup-ran ]] || exit 23\nprintf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"");
    success(&f.run(&[]));
}

#[test]
fn native_help_and_list_do_not_load_test_engine() {
    let f = Fixture::new();
    f.suite("core", "exit 0");
    f.suite("core-extra", "exit 0");
    let help = f.run(&["--help"]);
    success(&help);
    assert!(String::from_utf8_lossy(&help.stdout).contains("DOT_TEST_INCLUDE_PROVIDER=1"));
    let list = f.run(&["--list"]);
    success(&list);
    assert_eq!(list.stdout, b"core-extra\ncore\n");
}

#[test]
fn native_provider_suite_is_explicitly_opted_in() {
    let f = Fixture::new();
    let extensions = f.scope.path().join("extensions");
    fixture::executable(
        &extensions.join("tests/client-test"),
        "touch \"$HOME/client-ran\"; printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    std::fs::create_dir_all(f.home.join(".config/dot")).unwrap();
    std::fs::write(
        f.home.join(".config/dot/config"),
        format!(
            "version=1\nextension_api=1\nextensions_dir={}\ndependency_provider=none\n",
            extensions.display()
        ),
    )
    .unwrap();
    fixture::executable(
        &f.root.join("tests/run"),
        "touch \"$HOME/provider-ran\"; printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );

    let output = fixture::finish(
        f.command(&[])
            .env_remove("DOT_TEST_TESTS_DIR")
            .spawn()
            .unwrap(),
    );
    success(&output);
    assert!(f.home.join("client-ran").is_file());
    assert!(!f.home.join("provider-ran").exists());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("dot ("));

    let output = fixture::finish(
        f.command(&["dot"])
            .env_remove("DOT_TEST_TESTS_DIR")
            .spawn()
            .unwrap(),
    );
    success(&output);
    assert!(f.home.join("provider-ran").is_file());
    assert!(String::from_utf8_lossy(&output.stdout).contains("dot ("));

    std::fs::remove_file(f.home.join("provider-ran")).unwrap();
    let output = fixture::finish(
        f.command(&[])
            .env_remove("DOT_TEST_TESTS_DIR")
            .env("DOT_TEST_INCLUDE_PROVIDER", "1")
            .spawn()
            .unwrap(),
    );
    success(&output);
    assert!(f.home.join("client-ran").is_file());
    assert!(f.home.join("provider-ran").is_file());

    let output = fixture::finish(
        f.command(&[])
            .env_remove("DOT_TEST_TESTS_DIR")
            .env("DOT_TEST_INCLUDE_PROVIDER", "yes")
            .spawn()
            .unwrap(),
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stderr, b"DOT_TEST_INCLUDE_PROVIDER must be 0 or 1\n");
}

#[test]
fn native_absent_provider_suite_skips_and_unsafe_provider_fails() {
    // A release installation ships no provider corpus: selecting the
    // provider suite skips with the reason instead of failing as if
    // the suite had changed after discovery.
    let f = Fixture::new();
    let extensions = f.scope.path().join("extensions");
    fixture::executable(
        &extensions.join("tests/client-test"),
        "touch \"$HOME/client-ran\"; printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    std::fs::create_dir_all(f.home.join(".config/dot")).unwrap();
    std::fs::write(
        f.home.join(".config/dot/config"),
        format!(
            "version=1\nextension_api=1\nextensions_dir={}\ndependency_provider=none\n",
            extensions.display()
        ),
    )
    .unwrap();
    assert!(!f.root.join("tests/run").exists());

    let output = fixture::finish(
        f.command(&["dot"])
            .env_remove("DOT_TEST_TESTS_DIR")
            .spawn()
            .unwrap(),
    );
    success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("provider suite is not included in this installation"),
        "{stdout}"
    );
    assert!(!stdout.contains("changed after discovery"), "{stdout}");

    let output = fixture::finish(
        f.command(&[])
            .env_remove("DOT_TEST_TESTS_DIR")
            .env("DOT_TEST_INCLUDE_PROVIDER", "1")
            .spawn()
            .unwrap(),
    );
    success(&output);
    assert!(f.home.join("client-ran").is_file());

    // Present but untrusted at discovery is a failure naming the real
    // cause, and still only when the provider suite is selected.
    fixture::executable(
        &f.root.join("tests/run"),
        "touch \"$HOME/provider-ran\"; printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        f.root.join("tests/run"),
        std::fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    let output = fixture::finish(
        f.command(&[])
            .env_remove("DOT_TEST_TESTS_DIR")
            .spawn()
            .unwrap(),
    );
    success(&output);
    let output = fixture::finish(
        f.command(&["dot"])
            .env_remove("DOT_TEST_TESTS_DIR")
            .spawn()
            .unwrap(),
    );
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("dot: unsafe test suite:"), "{stdout}");
    assert!(!stdout.contains("changed after discovery"), "{stdout}");
    assert!(!f.home.join("provider-ran").exists());
}

#[test]
fn native_argument_errors_precede_execution() {
    let f = Fixture::new();
    f.suite("core", "exit 0");
    for (args, expected) in [
        (vec!["-j"], "missing value for -j\n"),
        (vec!["-j", "01"], "invalid jobs value: 01\n"),
        (
            vec!["--jobs=1000000000"],
            "invalid jobs value: 1000000000\n",
        ),
        (vec!["--jobs=oops"], "invalid jobs value: oops\n"),
        (vec!["--bogus"], "unknown option: --bogus\n"),
        (vec!["missing"], "unknown test: missing\n"),
    ] {
        let output = f.run(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(output.stderr, expected.as_bytes(), "{args:?}");
    }
}

#[test]
fn native_filters_deduplicate_and_classify_results() {
    let f = Fixture::new();
    f.suite(
        "core",
        "printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    f.suite(
        "core-extra",
        "printf 'skip\\tfixture unavailable\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    f.suite("coreutils", "exit 99");
    let output = f.run(&["-s", "core", "core-extra"]);
    success(&output);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("1 passed, 1 skipped (2 total)"));
    assert!(text.contains("fixture unavailable"));
    assert!(!text.contains("coreutils"));
}

#[test]
fn native_malformed_results_fail_closed() {
    for (body, diagnostic) in [
        ("exit 0", "completed without a structured result"),
        (
            "printf 'complete\\t1\\t00\\n' >\"$DOT_TEST_RESULT_FILE\"",
            "emitted an invalid structured result",
        ),
        (
            "printf 'complete\\t1\\t0\\nextra\\n' >\"$DOT_TEST_RESULT_FILE\"",
            "emitted an invalid structured result",
        ),
    ] {
        let f = Fixture::new();
        f.suite("core", body);
        let output = f.run(&[]);
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains(diagnostic));
    }
}

#[test]
fn native_source_home_cannot_borrow_spoofed_host_authority() {
    let f = Fixture::new();
    let source = f.scope.path().join("unrelated");
    std::fs::create_dir_all(source.join(".local/lib/dotfiles/tests")).unwrap();
    std::fs::write(source.join(".local/lib/dotfiles/tests/helpers.sh"), "").unwrap();
    let output = fixture::finish(
        f.command(&["--help"])
            .env("DOT_TEST_SOURCE_HOME", &source)
            .env("DOT_TEST_HOST_HOME", &source)
            .spawn()
            .unwrap(),
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("source home does not match the configured base repository")
    );
}

#[test]
fn native_suite_stdin_is_closed_in_both_modes() {
    let f = Fixture::new();
    f.suite(
        "stdin",
        "if read -r line; then exit 3; fi\nprintf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    for args in [vec![], vec!["-s"]] {
        success(&f.run(&args));
    }
}

#[test]
fn native_revalidates_queued_suite_before_spawn() {
    let f = Fixture::new();
    f.suite("alpha", "touch \"$HOME/ready\"; until [[ -f $HOME/release ]]; do sleep 0.02; done\nprintf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"");
    f.suite(
        "beta",
        "touch \"$HOME/beta-ran\"; printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    let child = f.command(&["-j", "1"]).spawn().unwrap();
    fixture::poll(|| f.home.join("ready").exists());
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        f.suites.join("beta-test"),
        std::fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    std::fs::write(f.home.join("release"), "").unwrap();
    let output = fixture::finish(child);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("test suite changed after discovery: beta-test")
    );
    assert!(!f.home.join("beta-ran").exists());
}

#[test]
fn native_discovery_refuses_an_unsafe_suite_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = Fixture::new();
    let extensions = f.scope.path().join("extensions");
    fixture::executable(&extensions.join("tests/unsafe-test"), "exit 0");
    std::fs::create_dir_all(f.home.join(".config/dot")).unwrap();
    std::fs::write(
        f.home.join(".config/dot/config"),
        format!(
            "version=1\nextension_api=1\nextensions_dir={}\ndependency_provider=none\n",
            extensions.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        extensions.join("tests/unsafe-test"),
        std::fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    let output = fixture::finish(
        f.command(&["--list"])
            .env_remove("DOT_TEST_TESTS_DIR")
            .spawn()
            .unwrap(),
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        output.stderr,
        format!(
            "dot: unsafe test extension: {}\n",
            extensions.join("tests/unsafe-test").display()
        )
        .as_bytes()
    );
}

#[test]
fn public_result_reporter_rejects_noncanonical_counts_without_writing() {
    let f = Fixture::new();
    let result = f.scope.path().join("result");
    std::fs::write(&result, b"").unwrap();
    let output = std::process::Command::new(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("lib/dot/public/test-reporter-v1"),
    )
    .args(["complete", "1", "08"])
    .env_clear()
    .env("PATH", std::env::var_os("PATH").unwrap())
    .env("DOT_TEST_RESULT_FILE", &result)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .output()
    .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stdout, b"");
    assert_eq!(output.stderr, b"");
    assert_eq!(std::fs::read(result).unwrap(), b"");
}

#[test]
fn native_skip_detail_preserves_spaces() {
    let f = Fixture::new();
    f.suite(
        "skip",
        "printf 'skip\\t  reason  \\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    let output = f.run(&[]);
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains(":   reason  \n"));
}

#[test]
fn native_base_identity_failure_has_one_diagnostic() {
    let f = Fixture::new();
    let record = f.home.join(".local/state/dot/init/completed");
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(record, "malformed\n").unwrap();
    let output = f.run(&["--list"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        output.stderr,
        b"dot: malformed initialization identity record\n"
    );
}

#[test]
fn native_nonregular_result_cannot_block_completion() {
    let f = Fixture::new();
    f.suite(
        "fifo",
        "rm \"$DOT_TEST_RESULT_FILE\"; mkfifo \"$DOT_TEST_RESULT_FILE\"",
    );
    let output = f.run(&[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("completed without a structured result")
    );
}

#[test]
fn native_output_replacement_cannot_redirect_the_reader() {
    let f = Fixture::new();
    f.suite("output", "path=${DOT_TEST_RESULT_FILE%.result}.out; rm \"$path\"; mkfifo \"$path\"; echo ORIGINAL; printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"");
    let output = f.run(&["-v"]);
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("ORIGINAL"));
}

#[test]
fn native_automatic_jobs_uses_runtime_darwin_fallback() {
    let f = Fixture::new();
    let bin = f.scope.path().join("tools");
    std::fs::create_dir(&bin).unwrap();
    fixture::executable(&bin.join("getconf"), "exit 0");
    fixture::executable(&bin.join("uname"), "printf 'Darwin\\n'");
    fixture::executable(&bin.join("sysctl"), "printf '7\\n'");
    for index in 0..8 {
        f.suite(
            &format!("jobs-{index}"),
            "[[ $DOT_TEST_JOBS == 7 ]] || exit 1\nprintf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
        );
    }
    let output = fixture::finish(f.command(&[]).env("PATH", bin).spawn().unwrap());
    success(&output);
}

/// Runs eight suites that each assert the effective `DOT_TEST_JOBS`, with a
/// processor probe that reports 64, under the given `PREFIX` and request.
fn assert_jobs_under_prefix(prefix: &str, request: &[(&str, &str)], args: &[&str], expected: u32) {
    let f = Fixture::new();
    let bin = f.scope.path().join("tools");
    std::fs::create_dir(&bin).unwrap();
    fixture::executable(&bin.join("getconf"), "printf '64\\n'");
    for index in 0..8 {
        f.suite(
            &format!("jobs-{index}"),
            &format!(
                "[[ $DOT_TEST_JOBS == {expected} ]] || exit 1\nprintf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\""
            ),
        );
    }
    let mut command = f.command(args);
    command.env("PATH", &bin).env("PREFIX", prefix);
    for (name, value) in request {
        command.env(name, value);
    }
    let output = fixture::finish(command.spawn().unwrap());
    success(&output);
}

#[test]
fn native_automatic_jobs_run_one_at_a_time_on_termux() {
    // A parallel run gets the whole Termux app killed on a phone, so the
    // default ignores the processor probe there.
    assert_jobs_under_prefix("/data/data/com.termux/files/usr", &[], &[], 1);
}

#[test]
fn native_explicit_jobs_still_win_on_termux() {
    let termux = "/data/data/com.termux/files/usr";
    assert_jobs_under_prefix(termux, &[("DOT_TEST_JOBS", "3")], &[], 3);
    assert_jobs_under_prefix(termux, &[], &["-j", "2"], 2);
}

#[test]
fn native_automatic_jobs_ignore_a_non_termux_prefix() {
    // Only Termux's `PREFIX` changes the default; Homebrew-style or empty
    // values keep the probe (capped at 8 here by the eight suites).
    assert_jobs_under_prefix("/opt/homebrew", &[], &[], 8);
    assert_jobs_under_prefix("", &[], &[], 8);
}

#[test]
fn native_automatic_jobs_preserves_probe_whitespace() {
    for getconf in ["printf ' 7 \\n'", "printf '   \\n'"] {
        let f = Fixture::new();
        let bin = f.scope.path().join("tools");
        std::fs::create_dir(&bin).unwrap();
        fixture::executable(&bin.join("getconf"), getconf);
        fixture::executable(&bin.join("uname"), "printf 'Darwin\\n'");
        fixture::executable(&bin.join("sysctl"), "printf '7\\n'");
        for index in 0..8 {
            f.suite(
                &format!("jobs-{index}"),
                "[[ $DOT_TEST_JOBS == 4 ]] || exit 1\nprintf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
            );
        }
        success(&fixture::finish(
            f.command(&[]).env("PATH", bin).spawn().unwrap(),
        ));
    }
}

#[test]
#[cfg(all(unix, not(target_os = "macos")))]
fn native_registered_source_keeps_non_utf8_path_identity() {
    use std::os::unix::ffi::OsStringExt;
    let f = Fixture::new();
    let git = |args: Vec<std::ffi::OsString>| {
        let output = dot_test_support::git()
            .args(args)
            .env("HOME", &f.home)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git fixture: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(vec![
        "init".into(),
        "-q".into(),
        "--separate-git-dir".into(),
        f.home.join(".dotfiles").into_os_string(),
        f.home.as_os_str().to_owned(),
    ]);
    for (key, value) in [
        ("user.name", "fixture".into()),
        ("user.email", "fixture@example.invalid".into()),
        ("core.worktree", f.home.as_os_str().to_owned()),
        (
            "remote.origin.url",
            f.scope.path().join("origin.git").into_os_string(),
        ),
    ] {
        git(vec![
            "-C".into(),
            f.home.as_os_str().to_owned(),
            "config".into(),
            key.into(),
            value,
        ]);
    }
    let tests = f.home.join(".local/lib/dotfiles/tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(tests.join("helpers.sh"), "").unwrap();
    fixture::executable(
        &tests.join("source-test"),
        "printf 'HOME=%s\\nSOURCE=%s\\nHOST=%s\\nPATH=%s\\n' \"$HOME\" \"$DOT_TEST_SOURCE_HOME\" \"$DOT_TEST_HOST_HOME\" \"$PATH\"\nprintf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    git(vec![
        "-C".into(),
        f.home.as_os_str().to_owned(),
        "add".into(),
        ".local".into(),
    ]);
    git(vec![
        "-C".into(),
        f.home.as_os_str().to_owned(),
        "-c".into(),
        "core.hooksPath=/dev/null".into(),
        "commit".into(),
        "-qm".into(),
        "fixture".into(),
    ]);
    let source = f
        .scope
        .path()
        .join(std::ffi::OsString::from_vec(b"source-\xff".to_vec()));
    git(vec![
        "-C".into(),
        f.home.as_os_str().to_owned(),
        "worktree".into(),
        "add".into(),
        "-q".into(),
        "-b".into(),
        "source".into(),
        source.as_os_str().to_owned(),
    ]);
    let output = fixture::finish(
        f.command(&["--list"])
            .env_remove("DOT_TEST_TESTS_DIR")
            .env("DOT_TEST_SOURCE_HOME", &source)
            .spawn()
            .unwrap(),
    );
    success(&output);
    assert_eq!(output.stdout, b"dot\nsource\n");

    let output = fixture::finish(
        f.command(&["-s", "-v", "source"])
            .env_remove("DOT_TEST_TESTS_DIR")
            .env("DOT_TEST_SOURCE_HOME", &source)
            .spawn()
            .unwrap(),
    );
    success(&output);
    let mut home_line = b"HOME=".to_vec();
    home_line.extend_from_slice(source.as_os_str().as_encoded_bytes());
    home_line.push(b'\n');
    assert!(
        output
            .stdout
            .windows(home_line.len())
            .any(|part| part == home_line)
    );
    let mut source_line = b"SOURCE=".to_vec();
    source_line.extend_from_slice(source.as_os_str().as_encoded_bytes());
    source_line.push(b'\n');
    assert!(
        output
            .stdout
            .windows(source_line.len())
            .any(|part| part == source_line)
    );
    let host_line = format!("HOST={}\n", f.home.display());
    assert!(
        output
            .stdout
            .windows(host_line.len())
            .any(|part| part == host_line.as_bytes())
    );
    let mut source_bin = b"PATH=".to_vec();
    source_bin.extend_from_slice(source.as_os_str().as_encoded_bytes());
    source_bin.extend_from_slice(b"/.local/bin:");
    assert!(
        output
            .stdout
            .windows(source_bin.len())
            .any(|part| part == source_bin)
    );

    // Named suites test the worktree they are started from, as its source home.
    f.suite(
        "named",
        "printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    let output = fixture::finish(f.command(&["named"]).current_dir(&source).spawn().unwrap());
    success(&output);
    assert!(!String::from_utf8_lossy(&output.stdout).contains(NOTICE));
}

#[test]
fn native_suite_observes_pre_override_system_tmpdir() {
    let f = Fixture::new();
    f.suite(
        "core",
        "printf '%s\\n%s\\n' \"$DOT_TEST_SYSTEM_TMPDIR\" \"$TMPDIR\" >\"$HOME/observed\"; printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    let output = f.run(&[]);
    success(&output);
    let observed = std::fs::read_to_string(f.home.join("observed")).unwrap();
    let mut lines = observed.lines();
    let system = lines.next().unwrap();
    let tmpdir = lines.next().unwrap();
    assert_eq!(system, f.scope.path().join("tmp").to_str().unwrap());
    assert_ne!(system, tmpdir);
    assert!(tmpdir.starts_with(system));
}

/// The Git behind the launcher is the system's own. On macOS that is not the
/// `/usr/bin/git` shim, which looks up the developer tools on every call.
#[test]
fn native_suites_start_the_system_git_directly() {
    let f = Fixture::new();
    f.suite(
        "core",
        "{ type -P git; /usr/bin/env -u GIT_EXEC_PATH \"$DOT_TEST_SYSTEM_GIT\" --exec-path; \
         git version; \"$DOT_TEST_SYSTEM_GIT\" version; git submodule -h; } \
         >\"$HOME/observed\" 2>&1; printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    success(&f.run(&[]));
    let observed = std::fs::read_to_string(f.home.join("observed")).unwrap();
    let mut lines = observed.lines();
    let (git, exec_path) = (lines.next().unwrap(), lines.next().unwrap());
    if cfg!(target_os = "macos") {
        assert_eq!(git, format!("{exec_path}/git"), "{observed}");
    } else {
        assert!(git.ends_with("/system-git/git"), "{observed}");
    }
    assert_eq!(
        lines.next(),
        lines.next(),
        "another Git version: {observed}"
    );
    // `git submodule` is a program of its own, which Git has to find.
    assert!(observed.contains("usage: git submodule"), "{observed}");
}

/// Caller variables that address the live session and must not reach a suite.
const SCRUBBED: [&str; 16] = [
    "TMUX",
    "TMUX_PANE",
    "HERDR_BIN_PATH",
    "HERDR_CONFIG_PATH",
    "HERDR_ENV",
    "HERDR_PANE_ID",
    "HERDR_SESSION",
    "HERDR_TAB_ID",
    "HERDR_WORKSPACE_ID",
    "VSCODE_IPC_HOOK_CLI",
    "VSCODE_GIT_IPC_HANDLE",
    "WEZTERM_UNIX_SOCKET",
    "WEZTERM_PANE",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "SSH_AUTH_SOCK",
];

/// Fail-closed overrides and a kept terminal identity.
const OBSERVED: [&str; 7] = [
    "TMUX_TMPDIR",
    "HERDR_SOCKET_PATH",
    "HERDR_CLIENT_SOCKET_PATH",
    "BROWSER",
    "DBUS_SESSION_BUS_ADDRESS",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
];

/// Which suite path `observe_session` launches through.
enum Launch {
    /// A client suite from `DOT_TEST_TESTS_DIR`.
    Client,
    /// The provider-owned `dot` suite, launched through its `tests/run`.
    Provider,
}

/// Run one suite that records `SCRUBBED` and `OBSERVED` as `NAME=value`
/// lines, or `NAME` alone when unset, under the given caller environment.
fn observe_session(launch: Launch, caller: &[(&str, &str)]) -> BTreeMap<String, Option<String>> {
    let f = Fixture::new();
    let body = format!(
        "for name in {}; do\n  if [[ -n ${{!name+x}} ]]; then printf '%s=%s\\n' \"$name\" \"${{!name}}\"; else printf '%s\\n' \"$name\"; fi\ndone >\"$HOME/observed\"\nprintf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
        [SCRUBBED.as_slice(), OBSERVED.as_slice()]
            .concat()
            .join(" ")
    );
    let mut command = match launch {
        Launch::Client => {
            f.suite("session", &body);
            f.command(&[])
        }
        Launch::Provider => {
            fixture::executable(&f.root.join("tests/run"), &body);
            let mut command = f.command(&["dot"]);
            command.env_remove("DOT_TEST_TESTS_DIR");
            command
        }
    };
    command.envs(caller.iter().copied());
    success(&fixture::finish(command.spawn().unwrap()));
    std::fs::read_to_string(f.home.join("observed"))
        .unwrap()
        .lines()
        .map(|line| match line.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (line.to_owned(), None),
        })
        .collect()
}

/// Assert every pointer is unset and every override holds its fail-closed value.
fn assert_fail_closed(observed: &BTreeMap<String, Option<String>>) {
    for name in SCRUBBED {
        assert_eq!(observed[name], None, "{name} reached the suite");
    }
    assert_eq!(observed["TMUX_TMPDIR"].as_deref(), Some("/dev/null"));
    assert_eq!(
        observed["HERDR_SOCKET_PATH"].as_deref(),
        Some("/dev/null/herdr.sock")
    );
    assert_eq!(
        observed["HERDR_CLIENT_SOCKET_PATH"].as_deref(),
        Some("/dev/null/herdr-client.sock")
    );
    assert_eq!(observed["BROWSER"].as_deref(), Some("false"));
    assert_eq!(
        observed["DBUS_SESSION_BUS_ADDRESS"].as_deref(),
        Some("disabled:")
    );
}

/// A caller session with every scrubbed pointer and override set to a fake.
/// Built from `SCRUBBED` so a name added there is always exercised.
fn fake_session() -> Vec<(&'static str, &'static str)> {
    let mut caller: Vec<_> = SCRUBBED
        .iter()
        .filter(|name| **name != "HERDR_ENV")
        .map(|name| (*name, "/nonexistent/live-session"))
        .collect();
    caller.extend([
        ("TMUX_TMPDIR", "/nonexistent/tmux-root"),
        ("HERDR_ENV", "1"),
        ("HERDR_SOCKET_PATH", "/nonexistent/herdr.sock"),
        ("HERDR_CLIENT_SOCKET_PATH", "/nonexistent/herdr-client.sock"),
        ("BROWSER", "/nonexistent/browser"),
        ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/bus"),
        ("TERM_PROGRAM", "herdr"),
        ("TERM_PROGRAM_VERSION", "0.9.5"),
    ]);
    caller
}

#[test]
fn native_suites_do_not_inherit_the_live_session() {
    let observed = observe_session(Launch::Client, &fake_session());
    assert_fail_closed(&observed);
    assert_eq!(observed["TERM_PROGRAM"], None);
    assert_eq!(observed["TERM_PROGRAM_VERSION"], None);
}

#[test]
fn native_provider_suite_does_not_inherit_the_live_session() {
    let observed = observe_session(Launch::Provider, &fake_session());
    assert_fail_closed(&observed);
    assert_eq!(observed["TERM_PROGRAM"], None);
    assert_eq!(observed["TERM_PROGRAM_VERSION"], None);
}

#[test]
fn native_suites_fail_closed_without_a_caller_session() {
    assert_fail_closed(&observe_session(Launch::Client, &[]));
}

#[test]
fn native_provider_suites_fail_closed_without_a_caller_session() {
    assert_fail_closed(&observe_session(Launch::Provider, &[]));
}

#[test]
fn native_suites_keep_terminal_identity() {
    // A terminal identity other than Herdr still reaches existing suites.
    let observed = observe_session(
        Launch::Client,
        &[("TERM_PROGRAM", "tmux"), ("TERM_PROGRAM_VERSION", "3.8")],
    );
    assert_eq!(observed["TERM_PROGRAM"].as_deref(), Some("tmux"));
    assert_eq!(observed["TERM_PROGRAM_VERSION"].as_deref(), Some("3.8"));
}

/// A client with an installed `client-test` suite, and an overlay checkout
/// (`linked`, as a worktree would be) with an `overlay-test` of its own.
struct OverlayClient {
    f: Fixture,
    extensions: std::path::PathBuf,
    linked: std::path::PathBuf,
}

const OVERLAY_TESTS: &str = "home/.local/lib/dotfiles/tests";

impl OverlayClient {
    fn new() -> Self {
        let f = Fixture::new();
        let extensions = f.scope.path().join("extensions");
        let pass = "printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"";
        fixture::executable(&extensions.join("tests/client-test"), pass);
        std::fs::create_dir_all(f.home.join(".config/dot")).unwrap();
        std::fs::write(
            f.home.join(".config/dot/config"),
            format!(
                "version=1\nextension_api=1\nextensions_dir={}\ndependency_provider=none\n",
                extensions.display()
            ),
        )
        .unwrap();
        let linked = f.scope.path().join("overlay worktree");
        fixture::executable(&linked.join(OVERLAY_TESTS).join("overlay-test"), pass);
        checkout(&f, &linked);
        Self {
            f,
            extensions,
            linked,
        }
    }

    /// Runs the client's installed suites from `cwd`.
    fn run(&self, cwd: &std::path::Path, args: &[&str]) -> std::process::Output {
        fixture::finish(
            self.f
                .command(args)
                .env_remove("DOT_TEST_TESTS_DIR")
                .current_dir(cwd)
                .spawn()
                .unwrap(),
        )
    }

    fn notice(&self) -> String {
        let own = self.linked.canonicalize().unwrap().join(OVERLAY_TESTS);
        format!(
            "\n{NOTICE}\n  running:     {}\n  not running: {}\n\
             A pass says nothing about changes in this checkout.\n\
             To run its test files:\n  DOT_TEST_TESTS_DIR={} dot test\n\
             Those that find their code through DOT_TEST_SOURCE_HOME \
             still test the installed code.\n",
            self.extensions.join("tests").display(),
            own.display(),
            own.to_str().unwrap().replace(' ', "\\ "),
        )
    }
}

/// Makes `path` the root of a Git checkout.
fn checkout(f: &Fixture, path: &std::path::Path) {
    let git = dot_test_support::git()
        .args(["init", "-q"])
        .arg(path)
        .env("HOME", &f.home)
        .output()
        .unwrap();
    assert!(git.status.success());
}

const NOTICE: &str = "The test files in this checkout do not run:";

#[test]
fn native_overlay_checkout_is_told_that_its_suites_do_not_run() {
    let client = OverlayClient::new();
    for (cwd, args) in [
        (client.linked.clone(), &[][..]),
        (client.linked.join(OVERLAY_TESTS), &["-s"][..]),
        (client.linked.clone(), &["client"][..]),
    ] {
        let output = client.run(&cwd, args);
        success(&output);
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.matches(&client.notice()).count(), 2, "{text}");
        assert!(text.ends_with(&client.notice()), "{text}");
        let first = text.find(NOTICE).unwrap();
        assert!(
            first < text.find("client-test").unwrap(),
            "before the suites: {text}"
        );
    }
}

#[test]
fn native_overlay_checkout_is_told_after_a_failure_too() {
    let client = OverlayClient::new();
    fixture::executable(&client.extensions.join("tests/client-test"), "exit 1");
    let output = client.run(&client.linked, &[]);
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Failed: client-test"), "{text}");
    assert!(text.ends_with(&client.notice()), "{text}");
}

#[test]
fn native_named_overlay_suites_run_without_the_notice() {
    let client = OverlayClient::new();
    let output = fixture::finish(
        client
            .f
            .command(&[])
            .env("DOT_TEST_TESTS_DIR", client.linked.join(OVERLAY_TESTS))
            .current_dir(&client.linked)
            .spawn()
            .unwrap(),
    );
    success(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("overlay-test"), "{text}");
    assert!(!text.contains(NOTICE), "{text}");
}

#[test]
fn native_other_directories_and_listings_get_no_notice() {
    let client = OverlayClient::new();
    let bare = client.f.scope.path().join("unrelated");
    std::fs::create_dir_all(bare.join(OVERLAY_TESTS)).unwrap();
    std::fs::write(bare.join(OVERLAY_TESTS).join("helpers.sh"), "").unwrap();
    checkout(&client.f, &bare);
    for cwd in [&client.f.home, client.f.scope.path(), &bare] {
        let output = client.run(cwd, &[]);
        success(&output);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains(NOTICE), "{}: {text}", cwd.display());
    }
    let list = client.run(&client.linked, &["--list"]);
    success(&list);
    assert_eq!(list.stdout, b"dot\nclient\n");
}

#[test]
fn native_provider_suite_alone_gets_no_notice() {
    let client = OverlayClient::new();
    fixture::executable(
        &client.f.root.join("tests/run"),
        "printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    let output = client.run(&client.linked, &["dot"]);
    success(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains(NOTICE), "{text}");
}

#[test]
fn native_separate_base_clone_is_told_to_use_a_worktree() {
    let client = OverlayClient::new();
    let clone = client.f.scope.path().join("base clone");
    fixture::executable(&clone.join(".local/lib/dotfiles/tests/base-test"), "exit 1");
    checkout(&client.f, &clone);
    let output = client.run(&clone, &[]);
    success(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.matches(NOTICE).count(), 2, "{text}");
    assert!(
        text.ends_with("use a linked worktree of the base repository, not a separate clone.\n"),
        "{text}"
    );
    assert!(!text.contains("DOT_TEST_TESTS_DIR="), "{text}");
}

/// In the checkout behind the installed links, a filter can select only the
/// client's suites. The overlay's still are the installed ones.
#[test]
fn native_installed_overlay_checkout_gets_no_notice() {
    let client = OverlayClient::new();
    let home = &client.f.home;
    let tests = home.join(".local/lib/dotfiles/tests");
    let pass = "printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"";
    fixture::executable(&tests.join("client-test"), pass);
    let config = home.join(".config/dot");
    std::fs::write(
        config.join("config"),
        format!(
            "version=1\nextension_api=1\nextensions_dir={}\ndependency_provider=none\n",
            home.join(".local/lib/dotfiles").display()
        ),
    )
    .unwrap();
    std::fs::create_dir_all(config.join("overlays.d")).unwrap();
    std::fs::write(
        config.join("overlays.d/20-ov.conf"),
        "url=file:///fixture/ov.git\n",
    )
    .unwrap();
    let overlay = home.join(".dotfiles-ov");
    fixture::executable(&overlay.join(OVERLAY_TESTS).join("overlay-test"), pass);
    checkout(&client.f, &overlay);
    let remote = dot_test_support::git()
        .arg("-C")
        .arg(&overlay)
        .args(["remote", "add", "origin", "file:///fixture/ov.git"])
        .env("HOME", home)
        .output()
        .unwrap();
    assert!(remote.status.success());
    let rel = ".local/lib/dotfiles/tests/overlay-test";
    let target =
        dot::repos_overlays::record_link_target(rel, "ov", overlay.to_str().unwrap(), Some("git"))
            .expect("link target");
    std::os::unix::fs::symlink(&target, home.join(rel)).unwrap();
    let state = home.join(".local/state/dot");
    std::fs::create_dir_all(&state).unwrap();
    // Dot trusts neither a list nor a folder that others can write to.
    let manifest = state.join("overlay-links");
    std::fs::write(&manifest, format!("{rel}\tov\t{target}\n")).unwrap();
    seal(&manifest, 0o600);
    for dir in overlay.join(OVERLAY_TESTS).ancestors().take(6) {
        seal(dir, 0o700);
    }

    for args in [&[][..], &["client"][..], &["overlay"][..]] {
        let output = client.run(&overlay, args);
        success(&output);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains(NOTICE), "{args:?}: {text}");
    }
    let output = client.run(&client.linked, &["client"]);
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains(NOTICE));
}

fn seal(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn native_suites_get_per_suite_xdg_roots_and_no_lock_token() {
    let f = Fixture::new();
    f.suite(
        "isolation",
        "[[ ! -v DOT_UPDATE_LOCK_TOKEN ]] || exit 31\n\
         [[ ! -v DOT_REEXEC_ONCE && ! -v DOT_UPDATE_WARNED ]] || exit 32\n\
         for root in \"$XDG_CACHE_HOME\" \"$XDG_STATE_HOME\" \"$XDG_CONFIG_HOME\" \"$XDG_DATA_HOME\" \"$XDG_RUNTIME_DIR\"; do\n\
           [[ $root == \"$TMPDIR\"/* && -d $root ]] || exit 33\n\
         done\n\
         [[ $XDG_CONFIG_HOME != \"$XDG_DATA_HOME\" && $XDG_STATE_HOME != \"$XDG_RUNTIME_DIR\" ]] || exit 34\n\
         [[ $MISE_DATA_DIR == \"$HOME/.local/share/mise\" ]] || exit 35\n\
         [[ $MISE_CONFIG_DIR == \"$HOME/.config/mise\" ]] || exit 36\n\
         [[ $MISE_STATE_DIR == \"$HOME/.local/state/mise\" ]] || exit 37\n\
         [[ $MISE_CACHE_DIR == /caller/mise-cache ]] || exit 38\n\
         printf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\"",
    );
    let output = fixture::finish(
        f.command(&[])
            .env("MISE_CACHE_DIR", "/caller/mise-cache")
            .env("DOT_UPDATE_LOCK_TOKEN", "caller-claim")
            .env("DOT_REEXEC_ONCE", "1")
            .env("DOT_UPDATE_WARNED", "caller")
            .env("XDG_CONFIG_HOME", "/nonexistent/caller-config")
            .env("XDG_DATA_HOME", "/nonexistent/caller-data")
            .env("XDG_RUNTIME_DIR", "/nonexistent/caller-runtime")
            .spawn()
            .unwrap(),
    );
    success(&output);
}
