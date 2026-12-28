//! Process-replacement handoff from a running `dot update` to the Dot binary
//! its Tools stage just installed.
//!
//! When Shdeps upgrades a packaged Dot release in the middle of an update,
//! the rest of that run must not mix the running (old) engine with the new
//! release's hook runtime and library files. The engine records a
//! [`Handoff`] instead of continuing in place, the update command parks its
//! lock in it, and the binary entry point replaces the process with the new
//! binary through [`Handoff::run`] once its output relay has drained.
//!
//! `execve` keeps the PID and the process start time, which is exactly the
//! identity the update lock's re-entry check binds: the continuation finds
//! `DOT_UPDATE_LOCK_TOKEN` in its environment and re-enters the lock this
//! process already holds, so no other update can slip in between the two
//! halves of the run. Every path that does not exec drops the parked lock,
//! whose guard releases it.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::PathBuf;

use crate::update_lock::LockGuard;

/// Remove the handoff variables from this process's environment, which every
/// child spawned without an explicit environment inherits.
///
/// The binary entry calls this right after snapshotting the environment into
/// its runtime (which keeps them for the command boundary and the engine) and
/// before any thread exists. A release continuation receives the variables
/// through `execve`, so without this a `git pull` and the helpers it starts
/// (credential helpers, SSH control masters) would carry them.
#[doc(hidden)]
pub fn scrub_process_env() {
    for key in crate::update_engine::CONTINUATION_ENV {
        if std::env::var_os(key).is_some() {
            // SAFETY: called once at process entry, before any thread is
            // spawned, so no other thread can read the environment.
            unsafe { std::env::remove_var(key) };
        }
    }
}

/// A pending replacement of this process with an upgraded Dot binary.
#[derive(Debug)]
pub struct Handoff {
    program: PathBuf,
    args: Vec<OsString>,
    env: BTreeMap<OsString, OsString>,
    /// State home and trigger the run's outcome is recorded under. The outer
    /// run skips its own records because the continuation records the run;
    /// a handoff that never execs records the `fail` here instead (the cron
    /// line for a cron run, and the last-run stamp and cause for any run).
    record: Option<(PathBuf, crate::update_status::Trigger)>,
    lock: Option<LockGuard>,
}

impl Handoff {
    /// Describe the continuation: `program` with `args` (`argv[1..]`) under
    /// exactly `env`.
    pub(crate) fn new(
        program: PathBuf,
        args: Vec<OsString>,
        env: BTreeMap<OsString, OsString>,
        record: Option<(PathBuf, crate::update_status::Trigger)>,
    ) -> Self {
        Self {
            program,
            args,
            env,
            record,
            lock: None,
        }
    }

    /// Keep the update lock held across the exec instead of releasing it
    /// when the command returns.
    pub(crate) fn hold(&mut self, guard: LockGuard) {
        self.lock = Some(guard);
    }

    /// Replace this process with the continuation. `status` is the outer
    /// half's final status: the engine ended that half with 0, so anything
    /// else came from the process boundary. A cancellation or an unproven
    /// cleanup stops here with that status. An output delivery failure (1)
    /// still execs: the run converges in the new binary, which reports its
    /// own delivery, just as an in-place run kept converging after one.
    /// Returns only when no exec happened (`status`, or 1 when the exec
    /// failed); the parked lock is then released and the run records its
    /// `fail`.
    #[doc(hidden)]
    pub fn run(self, status: i32) -> i32 {
        if crate::cleanup::received_signal().is_some()
            || status == crate::cleanup::CLEANUP_INCOMPLETE_STATUS
        {
            self.abandon("cleanup did not finish before the handoff to the updated dot");
            return status;
        }
        let mut command = std::process::Command::new(&self.program);
        command.args(&self.args).env_clear().envs(&self.env);
        let error = crate::cleanup::exec_process(&mut command);
        let program = self.program.clone();
        let command = self
            .args
            .first()
            .map(|word| word.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Record and release before the diagnostic: the write below is the
        // one that can fail.
        self.abandon(&format!("cannot start the updated dot: {error}"));
        // A latched signal is a cancellation, not a failed handoff: the
        // entry point's exit maps it to `128 + signal`.
        if crate::cleanup::received_signal().is_none()
            && !crate::cleanup::cleanup_incomplete()
            && crate::cleanup::entry_stdio_open(libc::STDERR_FILENO)
        {
            // The output relay has already finished, so this is the one
            // write that goes straight to the entry stderr descriptor.
            let _ = writeln!(
                std::io::stderr(),
                "dot: cannot start the updated dot at {}: {error}; rerun `dot {command}` to finish",
                program.display()
            );
        }
        1
    }

    /// Give up the handoff: a run that was not cancelled records the failed
    /// run with `reason` as its cause, and dropping the parked guard
    /// releases the lock.
    fn abandon(self, reason: &str) {
        if crate::cleanup::received_signal().is_some() {
            return;
        }
        if let Some((state, trigger)) = &self.record {
            crate::update_status::record_failed_run(
                state,
                crate::update_engine::now_secs(),
                *trigger,
                (crate::update_status::STAGE_UPDATE, "dot", reason),
            );
        }
    }
}

/// The installed program that this process runs, as it was at one moment.
///
/// A command that waits for an update can find it replaced afterwards. It
/// would then go on with old code beside the new release's library files.
#[derive(Debug)]
pub(crate) struct InstalledProgram {
    path: PathBuf,
    /// Device, inode, size, and modification time; `None` without a file.
    identity: Option<[i64; 5]>,
}

impl InstalledProgram {
    /// The program under `source_root`. A development checkout has none there
    /// and is never replaced.
    pub(crate) fn of(source_root: &std::path::Path) -> Self {
        let path = source_root.join("dot");
        let identity = Self::identity(&path);
        Self { path, identity }
    }

    fn identity(path: &std::path::Path) -> Option<[i64; 5]> {
        use std::os::unix::fs::MetadataExt as _;

        // What cannot run is no program to continue in.
        let meta = std::fs::metadata(path)
            .ok()
            .filter(|meta| meta.is_file() && meta.mode() & 0o111 != 0)?;
        // Only compared, so a wrapped number is as good as the real one.
        Some([
            meta.dev() as i64,
            meta.ino() as i64,
            meta.size() as i64,
            meta.mtime(),
            meta.mtime_nsec(),
        ])
    }

    /// The program, when another one has taken its place since.
    pub(crate) fn replacement(&self) -> Option<PathBuf> {
        let now = Self::identity(&self.path)?;
        self.identity
            .is_some_and(|before| before != now)
            .then(|| self.path.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use dot_test_support::TempDir;

    /// Build a handoff holding the update lock under `state`. Callers hold
    /// the signal owner: `run` reads the process-wide signal latch, which
    /// signal-raising unit tests set while they own it.
    fn parked(state: &std::path::Path, cron: bool) -> Handoff {
        let log = crate::log::Log::new(false, false);
        let guard = crate::update_lock::acquire(state, false, &log, None, &mut Vec::new())
            .expect("update lock");
        let mut handoff = Handoff::new(
            PathBuf::from("/nonexistent/dot"),
            vec![OsString::from("update")],
            BTreeMap::new(),
            Some((
                state.to_path_buf(),
                if cron {
                    crate::update_status::Trigger::Cron
                } else {
                    crate::update_status::Trigger::Manual
                },
            )),
        );
        handoff.hold(guard);
        handoff
    }

    #[test]
    fn only_a_replaced_program_has_a_replacement() {
        let root = TempDir::new("installed-program").expect("root");
        let path = root.path().join("dot");
        let write = |path: &std::path::Path, text: &str, mode: u32| {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(path, text).expect("program");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
        };
        let missing = InstalledProgram::of(root.path());
        assert_eq!(missing.replacement(), None);
        write(&path, "one", 0o755);
        // One that was not there before belongs to nobody who runs.
        assert_eq!(missing.replacement(), None);
        let installed = InstalledProgram::of(root.path());
        assert_eq!(installed.replacement(), None);
        let next = root.path().join("next");
        write(&next, "two", 0o644);
        std::fs::rename(&next, &path).expect("replace");
        assert_eq!(installed.replacement(), None, "not executable");
        write(&next, "two", 0o755);
        std::fs::rename(&next, &path).expect("replace");
        assert_eq!(installed.replacement(), Some(path.clone()));
        std::fs::remove_file(&path).expect("remove");
        assert_eq!(installed.replacement(), None);
    }

    #[test]
    fn unproven_cleanup_abandons_without_exec_and_releases_the_lock() {
        // 125 is the one boundary status that must not exec (helpers may
        // still run); the program path would fail loudly if it were tried.
        let _signals = crate::cleanup::hold_signal_ownership_for_test();
        let state = TempDir::new("handoff-abandon").expect("state");
        let handoff = parked(state.path(), true);
        assert!(crate::update_lock::lock_path(state.path()).exists());
        let status = handoff.run(crate::cleanup::CLEANUP_INCOMPLETE_STATUS);
        assert_eq!(status, crate::cleanup::CLEANUP_INCOMPLETE_STATUS);
        assert!(!crate::update_lock::lock_path(state.path()).exists());
        let log = std::fs::read_to_string(crate::update_status::update_log_path(state.path()))
            .expect("cron outcome");
        let fields: Vec<&str> = log.trim_end().split(' ').skip(1).collect();
        assert_eq!(fields, ["fail", "update", "update:dot"]);
        // Like every other failure writer, it leaves the last-run stamp and
        // the cause doctor reads beside it.
        let last = crate::update_status::read_last_run(state.path()).expect("last run");
        assert_eq!(
            (last.outcome.as_str(), last.trigger.as_str()),
            ("fail", "cron")
        );
        let failure = crate::update_status::read_last_failure(state.path()).expect("cause");
        assert!(failure.describes(&last));
        assert_eq!(failure.items[0].stage, "update");
        assert!(failure.items[0].detail.contains("cleanup did not finish"));
    }

    #[test]
    fn abandoning_a_plain_run_writes_no_cron_outcome() {
        let _signals = crate::cleanup::hold_signal_ownership_for_test();
        let state = TempDir::new("handoff-abandon-plain").expect("state");
        let handoff = parked(state.path(), false);
        assert_eq!(handoff.run(crate::cleanup::CLEANUP_INCOMPLETE_STATUS), 125);
        assert!(!crate::update_lock::lock_path(state.path()).exists());
        assert!(!crate::update_status::update_log_path(state.path()).exists());
        // The hand run's first half recorded nothing (the continuation was
        // to), so the failed handoff is its outcome.
        let last = crate::update_status::read_last_run(state.path()).expect("last run");
        assert_eq!(
            (last.outcome.as_str(), last.trigger.as_str()),
            ("fail", "manual")
        );
    }

    #[test]
    fn a_failed_exec_names_the_binary_error_as_the_cause() {
        let _signals = crate::cleanup::hold_signal_ownership_for_test();
        let state = TempDir::new("handoff-exec-fail").expect("state");
        let handoff = parked(state.path(), true);
        assert_eq!(handoff.run(0), 1);
        assert!(!crate::update_lock::lock_path(state.path()).exists());
        let last = crate::update_status::read_last_run(state.path()).expect("last run");
        let failure = crate::update_status::read_last_failure(state.path()).expect("cause");
        assert!(failure.describes(&last), "{failure:?} vs {last:?}");
        assert!(
            failure.items[0]
                .detail
                .starts_with("cannot start the updated dot:"),
            "{failure:?}"
        );
    }
}
