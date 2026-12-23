//! Test-only helpers shared by Dot's integration-test binaries.
//!
//! Public so integration tests under `tests/` share one isolation
//! convention; never used by the shipped engine. Mirrors the `shdeps`
//! `test_support` pattern with std only (no `tempfile` dev-dependency):
//! pid plus a process-wide atomic counter keeps parallel
//! tests collision-free without wall-clock reads (immune to NTP steps
//! and coarse clocks), paths are canonicalized, and the guard removes
//! the directory on drop.

mod git;

pub use git::{
    GIT_USER_EMAIL, GIT_USER_NAME, git, isolate_git, launcher_paths,
    passwd_home_resolved_before_main, real_tool, real_tool_in, select_real_tool, system_path,
};

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);
static BASH: OnceLock<PathBuf> = OnceLock::new();
const EXEC_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const EXEC_READY_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// Absolute path to the Bash the hook runtime and shell suites run under.
///
/// Resolved once from the parent test process PATH — never from a
/// child's scrubbed or swapped env — so hermetic children still spawn
/// the interpreter the shell suite runs under (`#!/usr/bin/env bash`)
/// and a `DOT_BASH` hook runtime resolves. A bare `bash` looked up
/// at spawn time instead follows the child's env: under `env_clear`
/// without PATH that falls back to the OS default lookup, which finds
/// the macOS 3.2 trampoline whose `case`-pattern corners (e.g. a
/// trailing lone backslash) differ from the pinned 5.x runtime — a
/// silently wrong interpreter surfacing as a mystery failure.
///
/// The first `bash` on PATH reporting major version 4+ wins; with no
/// such binary resolution panics instead of testing the wrong runtime.
pub fn bash() -> &'static std::path::Path {
    BASH.get_or_init(|| {
        let mut tried: Vec<PathBuf> = Vec::new();
        let path = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path) {
            // Empty entries mean "cwd" to the shell, but a relative
            // interpreter would resolve against whatever directory a
            // later child sets — skip them rather than bind the
            // interpreter to a test's working directory.
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join("bash");
            if candidate.is_file() {
                if bash_major(&candidate) >= 4 {
                    return candidate;
                }
                tried.push(candidate);
            }
        }
        panic!(
            "no bash 4+ on PATH for the hook runtime (saw: {tried:?}); \
             install bash 5.x, the pinned runtime",
        );
    })
}

/// Copy a built Dot binary and wait until the kernel accepts it for execution.
///
/// Some filesystems transiently return `ETXTBSY` immediately after a copy.
/// Probe `--version` until `exec` itself succeeds instead of guessing at a
/// delay; the child's status is irrelevant because incomplete-root tests
/// intentionally exercise startup failure.
pub fn copy_dot_binary(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::copy(source, destination)?;
    std::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o755))?;
    wait_until_executable(destination, &["--version"])
}

/// Probe a newly published fixture executable until the kernel accepts it.
///
/// Linux filesystems can transiently return `ETXTBSY` after a copy or rename.
/// Retry only that condition with a bounded deadline; every other spawn error
/// is immediately actionable. The child's exit status is irrelevant because
/// callers use this only to establish exec readiness before the real test.
pub fn wait_until_executable(program: &Path, args: &[&str]) -> std::io::Result<()> {
    wait_until_executable_with(program, args, || {})
}

/// Argument that makes a fixture published by [`publish_fixture_script`] exit
/// before doing anything else, so the readiness probe is never counted as an
/// invocation or allowed to touch fixture state.
pub const FIXTURE_READY_ARG: &str = "--dot-fixture-ready";

/// Publish a `/bin/sh` fixture script and return once the kernel execs it.
///
/// `body` is everything after the shebang. A guard line is inserted first so
/// a call whose first argument is `FIXTURE_READY_ARG` exits 0 before the
/// body runs; the guard looks only at `$1` and ignores any further
/// arguments. Fixtures whose first argument is never that literal (Git
/// shims see `-C`, `--git-dir` or a subcommand such as `check-ref-format`;
/// fake shells see a script path) are otherwise unchanged.
///
/// Test binaries fork constantly from parallel threads. A fork that lands
/// while `fs::write` still holds the script open for writing hands the child
/// a copy of that descriptor until its own exec, and an exec of the script in
/// that window fails with `ETXTBSY`. Counting fixtures then lose an
/// invocation, and callers that read a spawn failure as "no value" take a
/// different path. One successful readiness exec proves no writer remains,
/// and none can reappear, so every later spawn of the fixture is race-free.
pub fn publish_fixture_script(path: &Path, body: &str) -> std::io::Result<()> {
    publish_fixture_executable(
        path,
        format!("#!/bin/sh\n[ \"${{1-}}\" != {FIXTURE_READY_ARG} ] || exit 0\n{body}").as_bytes(),
    )
}

/// Publish an executable fixture whose `contents` already exit 0, before any
/// side effect, when invoked with exactly [`FIXTURE_READY_ARG`].
///
/// For fixtures in another language; see [`publish_fixture_script`] for why
/// the readiness exec is required.
pub fn publish_fixture_executable(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, contents)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    wait_until_executable(path, &[FIXTURE_READY_ARG])
}

/// Create an executable fixture of any kind without this process ever
/// holding a writable descriptor to it.
///
/// [`publish_fixture_executable`] needs fixtures that exit early on
/// [`FIXTURE_READY_ARG`]. For anything else (interpreter scripts whose
/// first argument may be arbitrary, binaries, fixtures with side effects on
/// every run) this writes `contents` to a `.src` sibling, which is never
/// executed, and lets a `cp` child create the executable. The test process
/// only ever opens the source for writing, so a sibling test thread that
/// forks meanwhile cannot inherit a writer of the executable, and an exec
/// of it never fails with `ETXTBSY`. The mode is applied by path afterwards.
pub fn install_fixture_executable(
    path: impl AsRef<Path>,
    contents: impl AsRef<[u8]>,
    mode: u32,
) -> std::io::Result<()> {
    let path = path.as_ref();
    let mut source = path.as_os_str().to_owned();
    source.push(".src");
    let source = PathBuf::from(source);
    std::fs::write(&source, contents)?;
    // Absolute first: some tests narrow this process's PATH.
    let cp = ["/bin/cp", "/usr/bin/cp", "/system/bin/cp"]
        .iter()
        .map(Path::new)
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| Path::new("cp"));
    let status = std::process::Command::new(cp)
        .arg(&source)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .status()?;
    let _ = std::fs::remove_file(&source);
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "cp of fixture {} failed: {status}",
            path.display()
        )));
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Run [`wait_until_executable`] while observing each busy retry.
///
/// Root integration tests use the callback to deterministically hold and then
/// release a writer only after the kernel has reported `ETXTBSY`.
#[doc(hidden)]
pub fn wait_until_executable_with(
    program: &Path,
    args: &[&str],
    mut on_busy: impl FnMut(),
) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + EXEC_READY_TIMEOUT;
    loop {
        match std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                child.wait()?;
                return Ok(());
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && std::time::Instant::now() < deadline =>
            {
                on_busy();
                std::thread::sleep(EXEC_READY_POLL);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Copy a built Dot binary into a minimal checkout-shaped fixture.
///
/// Production derives executable hook authority from the physical binary, so
/// end-to-end fixtures that model a distinct source checkout must execute a
/// binary owned by that checkout instead of injecting `DOT_SOURCE_ROOT`. Test
/// callers use [`TempDir::new_exec`] so the resulting fixture is executable on
/// hosts where the general temporary directory is mounted `noexec`.
pub fn owned_dot_binary(root: &Path, source: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(root.join("lib/dot/public"))?;
    std::fs::create_dir_all(root.join("target/debug"))?;
    std::fs::write(
        root.join("Cargo.toml"),
        b"[package]\nname = 'dot-test-fixture'\nversion = '0.0.0'\n",
    )?;
    let binary = root.join("target/debug/dot");
    copy_dot_binary(source, &binary)?;
    Ok(binary)
}

/// Major version from `$BASH_VERSION` (`5.2.37(1)-release` -> 5);
/// 0 when the binary cannot be asked (treated as unusable above).
fn bash_major(candidate: &std::path::Path) -> u64 {
    let Ok(output) = std::process::Command::new(candidate)
        .arg("-c")
        .arg("echo $BASH_VERSION")
        .output()
    else {
        return 0;
    };
    String::from_utf8_lossy(&output.stdout)
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .parse()
        .unwrap_or(0)
}

/// Owned isolated temp directory, removed on drop.
///
/// Shared fixture directory with deterministic naming and isolation.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

/// Remove a stale directory left by a killed prior run, if any.
///
/// `TempDir` paths are `(name, pid, counter)`. A run killed before drop
/// (timeout, SIGKILL) never cleans up, and PID recycling hands a later
/// run the same path — `create_dir_all` would then silently reuse it, so
/// the earlier run's files poison exact-content assertions (an appended
/// trap marker double-counts; a ready marker short-circuits a start poll).
/// No live process can own this path — PIDs are unique while live and the
/// counter is unique per process — so anything already here is stale.
fn clear_stale_dir(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

impl TempDir {
    /// Create `dot-<name>-<pid>-<n>` under the system temp directory.
    ///
    /// `name` is a fixed test label, not user input, but it is validated
    /// anyway: a `..` or separator would break the isolation the type
    /// advertises, and tests copy-paste labels freely.
    pub fn new(name: &str) -> std::io::Result<Self> {
        Self::new_in(&std::env::temp_dir(), name)
    }

    /// Create the same layout for fixtures that must EXECUTE (fake
    /// binaries probed by `Command`). The system temp directory is not
    /// exec-capable everywhere — some CI images mount it `noexec` — so
    /// these live under the Cargo target directory instead, which is
    /// exec-capable by construction (test binaries run from it).
    /// `CARGO_TARGET_DIR` is honored when exported; otherwise this is
    /// `<crate>/target/dot-test-fixtures` (gitignored build output).
    pub fn new_exec(name: &str) -> std::io::Result<Self> {
        let root = std::env::var_os("CARGO_TARGET_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target"))
            .join("dot-test-fixtures");
        Self::new_in(&root, name)
    }

    fn new_in(root: &std::path::Path, name: &str) -> std::io::Result<Self> {
        if name.is_empty()
            || name.contains(['/', '\\', '\0'])
            || name.split(std::path::MAIN_SEPARATOR).count() != 1
            || name == "."
            || name == ".."
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("unsafe temp dir label: {name:?}"),
            ));
        }
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = root.join(format!("dot-{name}-{}-{n}", std::process::id()));
        clear_stale_dir(&path)?;
        std::fs::create_dir_all(&path)?;
        let path = path.canonicalize().unwrap_or_else(|_| path.clone());
        Ok(Self { path })
    }

    /// Isolated directory path.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Write fixture `bytes` to `name` inside the directory and return
    /// its path. `name` is a single path segment (same rules as labels);
    /// the post-write metadata check turns a vanished scratch dir into
    /// an explicit environmental panic instead of a misleading
    /// assertion failure downstream.
    pub fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        if name.is_empty() || name.contains(['/', '\\', '\0']) || name == "." || name == ".." {
            panic!("unsafe fixture name: {name:?}");
        }
        let path = self.path.join(name);
        std::fs::write(&path, bytes).expect("write fixture");
        // Post-write stat: the file must be visible before the code under
        // test runs; if scratch storage is flaky the failure points here.
        let size = std::fs::metadata(&path).expect("fixture visible").len();
        assert_eq!(size, bytes.len() as u64, "fixture short write: {name:?}");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_dir_cleanup_is_idempotent_and_removes_planted_files() {
        let stale = TempDir::new("stale-cleanup-probe").expect("create temp dir");
        let stale_path = stale.path().to_path_buf();
        std::fs::write(stale_path.join("terms"), b"15\n").expect("plant stale file");
        // Forgetting the guard simulates a run killed before drop: the
        // directory survives, and the next creation at this path must
        // clear it instead of reusing its content.
        std::mem::forget(stale);
        clear_stale_dir(&stale_path).expect("clear stale dir");
        assert!(!stale_path.exists());
        clear_stale_dir(&stale_path).expect("second clear is a no-op");
    }

    #[test]
    fn temp_dirs_are_unique_and_cleaned_up() {
        let first = TempDir::new("probe").expect("create temp dir");
        let second = TempDir::new("probe").expect("create temp dir");
        assert_ne!(first.path(), second.path());
        assert!(first.path().is_dir());
        let path = first.path().to_path_buf();
        drop(first);
        assert!(!path.exists());
    }

    #[test]
    fn exec_dir_runs_fixture_binaries() {
        // Guards the `noexec`-tmp CI failure: `new_exec` dirs must run
        // fixture binaries (the target dir is exec-capable by
        // construction, since test binaries execute from it).
        let dir = TempDir::new_exec("probe").expect("exec dir");
        let script = dir.path().join("probe.sh");
        std::fs::write(&script, "#!/bin/sh\necho ok\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
            wait_until_executable(&script, &[]).expect("fixture executable");
            let output = std::process::Command::new(&script)
                .output()
                .expect("spawn fixture");
            assert!(output.status.success());
            assert_eq!(output.stdout, b"ok\n");
        }
    }

    #[test]
    fn runtime_bash_is_absolute_and_modern() {
        // Regression pin for the macOS CI failure where a bare `bash`
        // under `env_clear` fell back to the 3.2 trampoline: the runtime
        // must be an absolute 4+ binary resolved from the parent PATH.
        let bash = super::bash();
        assert!(bash.is_absolute(), "runtime bash must be absolute");
        assert!(
            super::bash_major(bash) >= 4,
            "runtime bash must be 4+, got: {}",
            bash.display()
        );
    }

    #[test]
    fn unsafe_labels_are_rejected() {
        for label in ["", ".", "..", "a/b", "a\\b", "a\0b"] {
            assert!(
                TempDir::new(label).is_err(),
                "label must be rejected: {label:?}"
            );
        }
    }
}
