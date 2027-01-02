//! Runtime-owned launcher for the versioned extension worker.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::app::Runtime;
use crate::profile_lifecycle::{WorkerOutcome, WorkerRun};

/// Executes lifecycle hooks through the one versioned shell worker.
///
/// This type owns no lifecycle policy. It merely supplies the worker seam
/// after `profile_lifecycle` has validated a fixed hook and minted its
/// one-use context. Its snapshot keeps child startup and hook-visible paths
/// tied to the invocation Runtime rather than the parent process.
pub(crate) struct Worker {
    runtime: Runtime,
    extensions_dir: Option<PathBuf>,
    overlay_manifest: Option<PathBuf>,
    update_lock_token: Option<String>,
    quiet: bool,
    force: bool,
    verbose: bool,
    bash: Option<PathBuf>,
}

/// Resolved update-generation values exported to public hook APIs.
pub(crate) struct UpdateEnvironment<'a> {
    pub(crate) extensions_dir: &'a str,
    pub(crate) overlay_manifest: &'a str,
    pub(crate) update_lock_token: Option<&'a str>,
    pub(crate) quiet: bool,
    pub(crate) force: bool,
    pub(crate) verbose: bool,
}

/// One doctor extension's end: the worker outcome plus whether the
/// coordinator's deadline stopped it.
pub(crate) struct DoctorOutcome {
    pub(crate) rc: i32,
    pub(crate) output: Vec<u8>,
    /// The extension ran past its deadline and its session was stopped.
    pub(crate) timed_out: bool,
}

/// One pre-sync worker's separately routed process streams.
pub(crate) struct PreSyncOutcome {
    pub(crate) rc: i32,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    /// Set when the worker's session could not be torn down cleanly; `rc`
    /// is then nonzero whatever the hook itself returned.
    pub(crate) cleanup: Option<IncompleteCleanup>,
}

impl PreSyncOutcome {
    /// How the pre-sync coordinator sees this end.
    pub(crate) fn ran(&self) -> crate::pre_sync::Ran {
        match (&self.cleanup, self.rc) {
            (Some(cleanup), _) => crate::pre_sync::Ran::CleanupIncomplete {
                detail: cleanup.detail(),
                exit: cleanup.exit(),
            },
            (None, 0) => crate::pre_sync::Ran::Succeeded,
            (None, _) => crate::pre_sync::Ran::Failed,
        }
    }
}

/// One merge hook's end: the worker outcome plus, apart from it, whether
/// teardown of its session could not finish.
pub(crate) struct MergeOutcome {
    pub(crate) rc: i32,
    pub(crate) output: Vec<u8>,
    /// Set when teardown could not finish; `rc` is then nonzero whatever
    /// the hook itself returned.
    pub(crate) cleanup: Option<IncompleteCleanup>,
}

/// A hook session whose teardown could not finish, kept apart from the
/// hook's own failure: the hook may well have succeeded, and what needs
/// fixing is whatever it left running.
///
/// The supervisor still fails the hook (strict cleanup is deliberate: a
/// helper that outlives its hook can keep using the hook's descriptors),
/// but the report says so instead of a bare "failed".
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IncompleteCleanup {
    /// The hook's own exit status (`128 + signal` for a signal death), when
    /// the supervisor observed it.
    exit: Option<i32>,
    /// Processes still running in the hook's session that teardown could
    /// not stop safely; empty when the supervisor could not tell which.
    survivors: Vec<crate::cleanup::Survivor>,
    /// Survivors past the supervisor's naming cap.
    unnamed: usize,
    /// Why teardown failed, when no survivor says it.
    reason: Option<Unexplained>,
}

/// Why teardown failed without naming a process.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Unexplained {
    /// A program left the hook's session and still holds what only programs
    /// of that session get.
    InBackground,
    /// Whatever else the supervisor reported.
    Error(String),
}

/// Leading words of every [`IncompleteCleanup::detail`]. The detail is the
/// whole `update.last-failure` item for a hook, so it must say on its own
/// that cleanup, not the hook, failed.
pub(crate) const CLEANUP_INCOMPLETE: &str = "cleanup incomplete";

impl IncompleteCleanup {
    /// A report as the supervisor would build it, for coordinator tests.
    #[cfg(test)]
    pub(crate) fn new(exit: Option<i32>, survivors: Vec<crate::cleanup::Survivor>) -> Self {
        Self {
            exit,
            survivors,
            unnamed: 0,
            reason: None,
        }
    }

    /// Teardown failed without saying which process it could not stop;
    /// `error` is what it did say, if anything.
    fn unexplained(error: Option<&std::io::Error>) -> Self {
        Self {
            exit: None,
            survivors: Vec::new(),
            unnamed: 0,
            reason: error.map(|error| {
                if crate::cleanup::lease_still_open(error) {
                    Unexplained::InBackground
                } else {
                    Unexplained::Error(error.to_string())
                }
            }),
        }
    }

    fn from_refusal(refusal: &crate::cleanup::UnpinnedSurvivors) -> Self {
        Self {
            exit: refusal.exit.map(status_code),
            survivors: refusal.survivors.clone(),
            unnamed: refusal.unnamed,
            reason: None,
        }
    }

    /// One line for warnings and `update.last-failure`, e.g. `cleanup
    /// incomplete: the hook exited 0, but pid 4242 (helper, parent 1) was
    /// left running in the hook's session`.
    pub(crate) fn detail(&self) -> String {
        let named = self.survivors.iter().map(|survivor| match &survivor.name {
            Some(name) => format!("{} ({name}, parent {})", survivor.pid, survivor.parent),
            None => format!("{} (parent {})", survivor.pid, survivor.parent),
        });
        let mut items = named.collect::<Vec<_>>();
        if self.unnamed > 0 {
            items.push(format!("{} more", self.unnamed));
        }
        let count = self.survivors.len() + self.unnamed;
        if count == 0 {
            // The cause comes first: doctor cuts long details.
            return match (&self.reason, self.exit) {
                (Some(Unexplained::InBackground), _) => format!(
                    "{CLEANUP_INCOMPLETE}: a program that the hook put in the background was left \
                     running"
                ),
                (Some(Unexplained::Error(error)), _) => format!(
                    "{CLEANUP_INCOMPLETE}: dot could not confirm that the hook's processes \
                     stopped: {error}"
                ),
                (None, Some(code)) => format!(
                    "{CLEANUP_INCOMPLETE}: the hook exited {code}, but dot could not confirm \
                     that its processes stopped"
                ),
                (None, None) => format!(
                    "{CLEANUP_INCOMPLETE}: dot could not confirm that the hook's processes stopped"
                ),
            };
        }
        let (noun, verb) = if count == 1 {
            ("pid", "was")
        } else {
            ("pids", "were")
        };
        let list = english_list(&items);
        // "Left running" rather than "still running": teardown refused to
        // signal them, so they keep running after this report.
        match self.exit {
            Some(0) => format!(
                "{CLEANUP_INCOMPLETE}: the hook exited 0, but {noun} {list} {verb} left running \
                 in the hook's session"
            ),
            Some(code) => format!(
                "{CLEANUP_INCOMPLETE}: the hook exited {code}, and {noun} {list} {verb} left \
                 running in the hook's session"
            ),
            None => format!(
                "{CLEANUP_INCOMPLETE}: {noun} {list} {verb} left running in the hook's session"
            ),
        }
    }

    /// The hook's own exit status, when the supervisor observed it.
    pub(crate) fn exit(&self) -> Option<i32> {
        self.exit
    }
}

/// Whether a worker failure note with `status` describes the end of a hook
/// whose teardown could not finish, given its observed `exit`. The note is
/// written by the hook's own ERR/EXIT traps, so it carries the status the
/// hook ended with; with no observed status any note is this run's, since
/// every worker gets a fresh scratch directory.
pub(crate) fn note_describes_exit(exit: Option<i32>, status: i32) -> bool {
    exit.is_none_or(|code| code == status)
}

/// Whether a hook whose teardown could not finish also failed on its own.
/// `noted` says whether a note passed [`note_describes_exit`]: with no
/// observed exit status, only a note proves the hook failed.
///
/// Such a hook reports its own failure first (`failed`, its note, its last
/// line) and the teardown detail after; one that succeeded reports the
/// teardown alone, since that is all that needs fixing.
pub(crate) fn hook_failed(exit: Option<i32>, noted: bool) -> bool {
    match exit {
        Some(code) => code != 0,
        None => noted,
    }
}

/// `a`, `a and b`, or `a, b, and c`.
fn english_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

/// An exit status as the worker protocol's integer: the code, or `128 +
/// signal` for a signal death.
fn status_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt as _;

    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
}

enum CommandFailure {
    Invalid,
    Bash(crate::bash::Error),
}

impl Worker {
    /// Bind the refreshed configuration's extension root for a pre-sync
    /// worker. Runtime remains the source for every other child input.
    pub(crate) fn for_update(runtime: &Runtime, env: &UpdateEnvironment<'_>) -> Self {
        Self {
            runtime: runtime.clone(),
            extensions_dir: (!env.extensions_dir.is_empty())
                .then(|| PathBuf::from(env.extensions_dir)),
            overlay_manifest: (!env.overlay_manifest.is_empty())
                .then(|| PathBuf::from(env.overlay_manifest)),
            update_lock_token: env
                .update_lock_token
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            quiet: env.quiet,
            force: env.force,
            verbose: env.verbose,
            bash: None,
        }
    }

    /// Bind an already-resolved absolute Bash for doctor extensions. A native
    /// CLI process does not inherit Bash's non-exported `BASH` variable, while
    /// the former shell coordinator did; the coordinator therefore passes the
    /// interpreter capability it used for the runtime health probe.
    pub(crate) fn with_doctor(runtime: &Runtime, extensions_dir: &str, bash: PathBuf) -> Self {
        Self {
            runtime: runtime.clone(),
            extensions_dir: Some(PathBuf::from(extensions_dir)),
            overlay_manifest: None,
            update_lock_token: None,
            quiet: false,
            force: false,
            verbose: false,
            bash: Some(bash),
        }
    }

    /// Run the native pre-sync coordinator's one-use call through the same
    /// sanitized launcher used for lifecycle retirement.
    pub(crate) fn pre_sync(&mut self, call: &crate::pre_sync::Call) -> PreSyncOutcome {
        let command = match self.command(
            "pre-sync",
            &call.script,
            &call.temporary,
            &call.result,
            &call.context,
            &call.token,
        ) {
            Ok(command) => command,
            Err(CommandFailure::Invalid) => return failed_pre_sync(Vec::new()),
            Err(CommandFailure::Bash(error)) => {
                return failed_pre_sync(self.runtime.bash_error_line_once(&error));
            }
        };
        let outcome = separate(command, &call.temporary);
        // Like `launch`: the hook ran arbitrary user code that may
        // have replaced repository directories.
        crate::overlays::invalidate_worktree_cache();
        crate::startup::invalidate_revision_cache();
        crate::repos_base::invalidate_client_match_cache();
        crate::repos_config::invalidate_config_cache();
        outcome
    }

    /// Run one merge hook through the same authenticated worker boundary. Merge
    /// output deliberately keeps Bash's ordered `2>&1` capture contract.
    pub(crate) fn merge(
        &mut self,
        script: &Path,
        temporary: &Path,
        result: &Path,
        context: &Path,
        token: &str,
    ) -> MergeOutcome {
        let ended = self.launch_abortable(
            "merge", script, temporary, result, context, token, None, None,
        );
        MergeOutcome {
            rc: ended.outcome.rc,
            output: ended.outcome.output,
            cleanup: ended.cleanup,
        }
    }

    /// Run one doctor extension through the same sanitized, authenticated
    /// worker boundary used by lifecycle and merge hooks. Takes `&self` so
    /// the doctor coordinator can share one worker across concurrent
    /// extension threads; every launch owns its own session and scratch.
    ///
    /// Setting `abort` stops the extension's session with the same bounded
    /// graceful teardown a signal gets. The coordinator uses it to cancel
    /// sibling extensions when one worker thread fails, without depending
    /// on a process-wide signal. Passing `deadline` stops a hung extension
    /// the same way once it passes, and reports it as timed out. The
    /// supervisor re-checks the deadline after teardown, so an extension
    /// that exits only just before it (or leaves a helper running past it)
    /// can still read as timed out; its filed rows render either way.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn doctor(
        &self,
        script: &Path,
        temporary: &Path,
        result: &Path,
        context: &Path,
        token: &str,
        abort: &AtomicBool,
        deadline: Option<std::time::Instant>,
    ) -> DoctorOutcome {
        let ended = self.launch_abortable(
            "doctor",
            script,
            temporary,
            result,
            context,
            token,
            Some(abort),
            deadline,
        );
        let timed_out = ended.timed_out;
        let outcome = ended.without_report(script, &mut std::io::stderr());
        DoctorOutcome {
            rc: outcome.rc,
            output: outcome.output,
            timed_out,
        }
    }

    fn command(
        &self,
        mode: &str,
        script: &Path,
        result_dir: &Path,
        result_file: &Path,
        context: &Path,
        token: &str,
    ) -> Result<Command, CommandFailure> {
        let source_root = self.runtime.source_root();
        let source_root_text = source_root.to_str().ok_or(CommandFailure::Invalid)?;
        let result_text = result_file.to_str().ok_or(CommandFailure::Invalid)?;
        if crate::extension_worker::main_precheck(5, mode, source_root_text, result_text).is_err()
            || (mode == "deactivate"
                && !crate::extension_worker::deactivate_set_valid("retiring", 1))
        {
            return Err(CommandFailure::Invalid);
        }
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|span| i64::try_from(span.as_secs()).ok())
            .ok_or(CommandFailure::Invalid)?;
        let euid = crate::temp::current_uid().ok_or(CommandFailure::Invalid)?;
        let home = self
            .runtime
            .home()
            .to_str()
            .ok_or(CommandFailure::Invalid)?;
        let decoded = crate::overlay_context::consume(context, token, mode, home, euid, now_secs)
            .map_err(|_| CommandFailure::Invalid)?;
        let manifest = self
            .overlay_manifest
            .clone()
            .unwrap_or_else(|| self.runtime.state_home().join("dot/overlay-links"));
        let extensions_dir = self.extensions_dir.as_deref().unwrap_or(Path::new(""));
        let trust = crate::extension_trust::Inputs {
            euid,
            home: home.to_string(),
            extensions_dir: extensions_dir.to_string_lossy().into_owned(),
            manifest: manifest.to_string_lossy().into_owned(),
        };
        let (retiring_name, retiring_root) = if mode == "deactivate" {
            let record = decoded.records.first().ok_or(CommandFailure::Invalid)?;
            let script = script.to_str().ok_or(CommandFailure::Invalid)?;
            crate::extension_trust::deactivation_validate(record, script, home, euid)
                .map_err(|_| CommandFailure::Invalid)?;
            let mut fields = record.split('|');
            (
                fields.next().unwrap_or("").to_string(),
                fields.next().unwrap_or("").to_string(),
            )
        } else {
            if !crate::extension_trust::file_validate(script, &trust, &decoded.records) {
                return Err(CommandFailure::Invalid);
            }
            (String::new(), String::new())
        };
        let decoded_path = result_dir.join("worker-context");
        let record_count = decoded.records.len().to_string();
        let mut decoded_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&decoded_path)
            .map_err(|_| CommandFailure::Invalid)?;
        for field in [
            decoded.stage.as_str(),
            decoded.set_kind.as_str(),
            retiring_name.as_str(),
            retiring_root.as_str(),
            record_count.as_str(),
        ] {
            decoded_file
                .write_all(field.as_bytes())
                .map_err(|_| CommandFailure::Invalid)?;
            decoded_file
                .write_all(&[0])
                .map_err(|_| CommandFailure::Invalid)?;
        }
        for record in &decoded.records {
            decoded_file
                .write_all(record.as_bytes())
                .map_err(|_| CommandFailure::Invalid)?;
            decoded_file
                .write_all(&[0])
                .map_err(|_| CommandFailure::Invalid)?;
        }
        decoded_file.flush().map_err(|_| CommandFailure::Invalid)?;
        drop(decoded_file);
        let bash = match self.bash.clone() {
            Some(bash) => bash,
            None => self
                .runtime
                .bash()
                .map_err(CommandFailure::Bash)?
                .path()
                .to_path_buf(),
        };
        let (cache, data) = (
            xdg_home(&self.runtime, "XDG_CACHE_HOME", ".cache"),
            xdg_home(&self.runtime, "XDG_DATA_HOME", ".local/share"),
        );
        let (cache, data) = (
            cache.ok_or(CommandFailure::Invalid)?,
            data.ok_or(CommandFailure::Invalid)?,
        );
        let worker = source_root.join("lib/dot/public/hook-runtime-v1/worker.sh");
        let mut command = Command::new(bash);
        crate::bash::sanitized_env(&mut command, self.runtime.env());
        command
            .arg("--noprofile")
            .arg("--norc")
            .arg(worker)
            .arg(mode)
            .arg(script)
            .arg(result_file)
            .arg(decoded_path)
            .env("HOME", self.runtime.home())
            .env("DOT_SOURCE_ROOT", source_root)
            .env(
                "DOT_RUN_BOUNDED",
                source_root.join("lib/dot/public/run-bounded-v1"),
            )
            .env("TMPDIR", result_dir)
            .env("XDG_CONFIG_HOME", self.runtime.config_home())
            .env("XDG_STATE_HOME", self.runtime.state_home())
            .env("XDG_CACHE_HOME", cache)
            .env("XDG_DATA_HOME", data)
            // Public hook helpers use the manifest to validate overlay links.
            // Reassert it after `env_clear` so hooks see the same resolved
            // path the native engine used to build their context.
            .env("DOT_OVERLAY_MANIFEST", manifest)
            .current_dir(self.runtime.cwd())
            .stdin(Stdio::null());
        // The shell helpers ask Git local questions for every hook. Give them
        // the Git this engine runs; without one they use `git` from `PATH`, and
        // an inherited value never decides.
        match self.runtime.host_git() {
            Some(git) => command.env("DOT_HOST_GIT", git),
            None => command.env_remove("DOT_HOST_GIT"),
        };
        if let Some(extensions_dir) = &self.extensions_dir {
            command.env("DOT_EXTENSIONS_DIR", extensions_dir);
        }
        if let Some(token) = &self.update_lock_token {
            command.env("DOT_UPDATE_LOCK_TOKEN", token);
        }
        if self.quiet {
            command.env("DOT_QUIET", "1").env("SHDEPS_QUIET", "1");
        }
        if self.force {
            // DOT_FORCE only: synthesizing SHDEPS_FORCE here made any
            // hook that bootstraps Shdeps reinstall the healthy
            // provider tree on every forced run, defeating the
            // bootstrap withholding in the provider coordinator. The
            // provider run itself still receives the force.
            command.env("DOT_FORCE", "1");
        }
        if self.verbose {
            command.env("DOT_VERBOSE", "1").env("SHDEPS_LOG_LEVEL", "2");
        }
        Ok(command)
    }

    fn launch(
        &self,
        mode: &str,
        script: &Path,
        result_dir: &Path,
        result_file: &Path,
        context: &Path,
        token: &str,
    ) -> WorkerOutcome {
        self.launch_abortable(
            mode,
            script,
            result_dir,
            result_file,
            context,
            token,
            None,
            None,
        )
        .without_report(script, &mut std::io::stderr())
    }

    /// Launch one worker and supervise it to the end.
    #[allow(clippy::too_many_arguments)]
    fn launch_abortable(
        &self,
        mode: &str,
        script: &Path,
        result_dir: &Path,
        result_file: &Path,
        context: &Path,
        token: &str,
        abort: Option<&AtomicBool>,
        deadline: Option<std::time::Instant>,
    ) -> Ended {
        let command = match self.command(mode, script, result_dir, result_file, context, token) {
            Ok(command) => command,
            Err(CommandFailure::Invalid) => return Ended::failed(Vec::new()),
            Err(CommandFailure::Bash(error)) => {
                return Ended::failed(self.runtime.bash_error_line_once(&error));
            }
        };
        let outcome = combined(command, result_dir, abort, deadline);
        // The hook ran arbitrary user code: it may have replaced
        // repository directories, so memoized probe answers are
        // no longer trustworthy. Doctor extensions are diagnostics that run
        // alongside the doctor's own checks, which read those answers as of
        // the doctor's start, as they did when extensions ran last; clearing
        // them mid-run would only make those checks probe again.
        if mode != "doctor" {
            crate::overlays::invalidate_worktree_cache();
            crate::startup::invalidate_revision_cache();
            crate::repos_base::invalidate_client_match_cache();
            crate::repos_config::invalidate_config_cache();
        }
        outcome
    }
}

/// Resolve an XDG worker baseline exactly like `dot_xdg_home`: an absolute
/// explicit value wins, otherwise a usable absolute HOME receives its fixed
/// suffix. A malformed Runtime cannot safely launch the worker.
fn xdg_home(runtime: &Runtime, key: &str, fallback: &str) -> Option<PathBuf> {
    if let Some(value) = runtime.value(key) {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Some(path);
        }
    }
    let home = runtime.home();
    if !home.is_absolute() {
        return None;
    }
    if home == Path::new("/") {
        Some(PathBuf::from(format!("/{fallback}")))
    } else {
        Some(home.join(fallback))
    }
}

/// One supervised worker's end with combined output.
struct Ended {
    outcome: WorkerOutcome,
    /// The session was stopped at its deadline.
    timed_out: bool,
    /// Teardown could not finish; `outcome.rc` is then nonzero.
    cleanup: Option<IncompleteCleanup>,
}

impl Ended {
    /// A worker that could not be launched at all.
    fn failed(output: Vec<u8>) -> Self {
        Self {
            outcome: WorkerOutcome { rc: 1, output },
            timed_out: false,
            cleanup: None,
        }
    }

    /// The outcome for a caller that shows no teardown report of its own:
    /// the reason goes to stderr, since the plain failure would hide it.
    fn without_report(self, script: &Path, err: &mut dyn std::io::Write) -> WorkerOutcome {
        if let Some(cleanup) = &self.cleanup {
            let _ = writeln!(err, "dot: {}: {}", script.display(), cleanup.detail());
        }
        self.outcome
    }
}

/// The worker exit code for a supervised end. Anything but a status fails
/// the worker, an incomplete cleanup included: the hook's processes may
/// still be running, so its result cannot count as converged.
fn worker_rc(waited: &Waited) -> i32 {
    match waited {
        Waited::Status(rc) => *rc,
        Waited::TimedOut | Waited::Failed | Waited::CleanupIncomplete(_) => 1,
    }
}

/// Bash's `2>&1` gives both streams one open file description, so writes keep
/// their observable order. A private scratch file gives `Command` the same
/// property without racing independent stdout/stderr readers. A session
/// stopped at `deadline` still returns whatever it wrote before that.
fn combined(
    mut command: Command,
    result_dir: &Path,
    abort: Option<&AtomicBool>,
    deadline: Option<std::time::Instant>,
) -> Ended {
    let failed = || Ended::failed(Vec::new());
    let path = result_dir.join("worker-output");
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(_) => return failed(),
    };
    let stdout = match file.try_clone() {
        Ok(file) => file,
        Err(_) => return failed(),
    };
    command
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(file));
    let waited = wait_session(command, abort, deadline);
    let output = std::fs::read(&path).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    let rc = worker_rc(&waited);
    let timed_out = matches!(waited, Waited::TimedOut);
    Ended {
        outcome: WorkerOutcome { rc, output },
        timed_out,
        cleanup: waited.into_cleanup(),
    }
}

/// Allocate one private capture file under the worker's already-private
/// temporary directory. `create_new` keeps a malicious hook from replacing a
/// stream path before the parent opens it.
fn stream_file(result_dir: &Path, name: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    let path = result_dir.join(name);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok((path, file))
}

/// Capture pre-sync stdout and stderr independently, matching the shell's
/// inherited streams. Files avoid pipe backpressure deadlock; the surrounding
/// update engine already buffers its command streams, so this adds no output
/// limit beyond that established update boundary.
fn separate(mut command: Command, result_dir: &Path) -> PreSyncOutcome {
    let (stdout_path, stdout) = match stream_file(result_dir, "worker-stdout") {
        Ok(capture) => capture,
        Err(_) => return failed_pre_sync(Vec::new()),
    };
    let (stderr_path, stderr) = match stream_file(result_dir, "worker-stderr") {
        Ok(capture) => capture,
        Err(_) => {
            let _ = std::fs::remove_file(stdout_path);
            return failed_pre_sync(Vec::new());
        }
    };
    command
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    let waited = wait_session(command, None, None);
    let stdout = std::fs::read(&stdout_path).unwrap_or_default();
    let stderr = std::fs::read(&stderr_path).unwrap_or_default();
    let _ = std::fs::remove_file(stdout_path);
    let _ = std::fs::remove_file(stderr_path);
    PreSyncOutcome {
        rc: worker_rc(&waited),
        stdout,
        stderr,
        cleanup: waited.into_cleanup(),
    }
}

/// Run one user hook in its own session and retain the leader until every
/// descendant is gone, reducing the end to the worker's exit code.
#[cfg(test)]
fn wait(command: Command) -> Option<i32> {
    wait_abortable(command, None)
}

/// [`wait`], additionally stopping the session once `abort` is set.
#[cfg(test)]
fn wait_abortable(command: Command, abort: Option<&AtomicBool>) -> Option<i32> {
    match wait_session(command, abort, None) {
        Waited::Status(rc) => Some(rc),
        Waited::TimedOut | Waited::Failed | Waited::CleanupIncomplete(_) => None,
    }
}

/// How a supervised worker session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Waited {
    /// Exit status, or `128 + signal` for a signal death or interruption.
    Status(i32),
    /// The deadline passed; the session was stopped with the bounded
    /// TERM-then-KILL teardown.
    TimedOut,
    /// The launch, an abort, or teardown failed in a way that is not an
    /// incomplete cleanup (for example a signal-delivery error).
    Failed,
    /// The worker ended, but teardown could not prove that every process
    /// in its session stopped.
    CleanupIncomplete(IncompleteCleanup),
}

impl Waited {
    fn into_cleanup(self) -> Option<IncompleteCleanup> {
        match self {
            Waited::CleanupIncomplete(cleanup) => Some(cleanup),
            Waited::Status(_) | Waited::TimedOut | Waited::Failed => None,
        }
    }
}

/// Supervise one worker session until it exits, `abort` is set, or
/// `deadline` passes. The CLI owns the signal handler; parallel hook threads
/// only observe its atomic result and perform teardown for their own session.
///
/// An abort is the caller's own cancellation: its error is untyped, so it
/// stays a plain failure, and the supervisor gives a pending tick error
/// precedence over an unpinned-survivor refusal. Only the doctor passes
/// `abort`, and its outcome carries no teardown report.
///
/// Why teardown failed travels in the result, so that the caller can say it
/// next to the hook's name; nothing is printed here.
fn wait_session(
    command: Command,
    abort: Option<&AtomicBool>,
    deadline: Option<std::time::Instant>,
) -> Waited {
    let tick = |_| match abort {
        Some(abort) if abort.load(Ordering::SeqCst) => {
            Err(std::io::Error::other("doctor extension aborted"))
        }
        _ => Ok(()),
    };
    let mut unexplained = IncompleteCleanup::unexplained(None);
    let mut report = |error: &std::io::Error| {
        unexplained = IncompleteCleanup::unexplained(Some(error));
    };
    match crate::cleanup::supervise_session_reported(command, deadline, tick, &mut report) {
        Ok(crate::cleanup::SessionEnd::Exited(status)) => Waited::Status(status_code(status)),
        Ok(crate::cleanup::SessionEnd::Interrupted(signal)) => Waited::Status(128 + signal),
        Ok(crate::cleanup::SessionEnd::TimedOut) => Waited::TimedOut,
        Ok(crate::cleanup::SessionEnd::CleanupIncomplete) => Waited::CleanupIncomplete(unexplained),
        Err(error) => match crate::cleanup::unpinned_survivors(&error) {
            Some(refusal) => Waited::CleanupIncomplete(IncompleteCleanup::from_refusal(refusal)),
            None => Waited::Failed,
        },
    }
}

fn failed_pre_sync(stderr: Vec<u8>) -> PreSyncOutcome {
    PreSyncOutcome {
        rc: 1,
        stdout: Vec::new(),
        stderr,
        cleanup: None,
    }
}

impl WorkerRun for Worker {
    fn run(
        &mut self,
        script: &Path,
        result_dir: &Path,
        result_file: &Path,
        context: &Path,
        token: &str,
    ) -> WorkerOutcome {
        self.launch(
            "deactivate",
            script,
            result_dir,
            result_file,
            context,
            token,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use super::{UpdateEnvironment, Worker, wait, wait_abortable};
    use crate::app::Runtime;
    use crate::log::Log;
    use crate::profile_lifecycle;
    use dot_test_support::TempDir;

    #[test]
    fn abort_flag_stops_a_running_worker_session() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let scope = TempDir::new("hook-worker-abort").expect("scope");
        let marker = scope.path().join("pid");
        // Only the abort ends the session, and a failed start assertion
        // never raises it, leaving the scope to join a session that runs
        // until its leader exits. The leader therefore gives up on its own
        // after at least 300s, far past this test's 15s bound.
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "echo $$ >\"$1\"; for _ in {1..300}; do sleep 1; done",
                "hook-abort",
            ])
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let abort = AtomicBool::new(false);
        let started = std::time::Instant::now();
        std::thread::scope(|threads| {
            let session = threads.spawn(|| wait_abortable(command, Some(&abort)));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while std::fs::read_to_string(&marker).map_or(true, |pid| pid.trim().is_empty()) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "session never started"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            abort.store(true, Ordering::SeqCst);
            // An aborted session is not a normal exit, so it reads as a
            // failed launch rather than any worker status.
            assert_eq!(session.join().expect("session thread"), None);
        });
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "abort did not stop the session promptly"
        );
        let pid: i32 = std::fs::read_to_string(&marker)
            .expect("pid")
            .trim()
            .parse()
            .expect("pid number");
        // SAFETY: signal 0 only probes the fixture PID; a reaped session
        // leader reports ESRCH.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "aborted session survived");
    }

    fn git_repo(path: &Path, origin: &str) {
        std::fs::create_dir_all(path).expect("repo directory");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("repo directory mode");
        let status = dot_test_support::git()
            .arg("init")
            .arg("-q")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git init");
        assert!(status.success(), "git init {}", path.display());
        let status = dot_test_support::git()
            .arg("-C")
            .arg(path)
            .arg("remote")
            .arg("add")
            .arg("origin")
            .arg(origin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git remote add");
        assert!(status.success(), "git remote add {}", path.display());
    }

    fn checkout(home: &Path, script: &[u8]) -> String {
        let repo = home.join(".dotfiles-web");
        git_repo(&repo, "file:///repo/web.git");
        let hook_dir = repo.join("dot");
        std::fs::create_dir(&hook_dir).expect("hook directory");
        std::fs::set_permissions(&hook_dir, std::fs::Permissions::from_mode(0o755))
            .expect("hook directory mode");
        let hook = hook_dir.join("profile-deactivate");
        std::fs::write(&hook, script).expect("hook script");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o600))
            .expect("hook script mode");
        format!(
            "web|{}|file:///repo/web.git|{}/conf/10-web.conf|false|git",
            repo.display(),
            home.display()
        )
    }

    fn runtime(home: &Path, state: &Path, bash_env: &Path) -> Runtime {
        let path = std::env::var_os("PATH").expect("test PATH");
        let env = BTreeMap::from([
            (OsString::from("HOME"), home.as_os_str().to_owned()),
            (
                OsString::from("XDG_STATE_HOME"),
                state.as_os_str().to_owned(),
            ),
            (OsString::from("PATH"), path),
            (
                OsString::from("BASH"),
                dot_test_support::bash().as_os_str().to_owned(),
            ),
            (OsString::from("BASH_ENV"), bash_env.as_os_str().to_owned()),
            (
                OsString::from("DOT_SOURCE_ROOT"),
                OsString::from(env!("CARGO_MANIFEST_DIR")),
            ),
            (OsString::from("LC_ALL"), OsString::from("C")),
        ]);
        Runtime::from_env(&env, home).expect("runtime")
    }

    fn run(runtime: &Runtime, home: &Path, record: &str) -> (i32, Vec<u8>, Vec<u8>) {
        let log = Log::new(false, false);
        let manifest = runtime.state_home().join("dot/overlay-links");
        let mut worker = Worker::for_update(
            runtime,
            &UpdateEnvironment {
                extensions_dir: "",
                overlay_manifest: manifest.to_str().expect("manifest text"),
                update_lock_token: None,
                quiet: false,
                force: false,
                verbose: false,
            },
        );
        let mut out = Vec::new();
        let mut warnings = Vec::new();
        let tmpdir = home.join("scratch");
        std::fs::create_dir(&tmpdir).expect("scratch directory");
        let inputs = profile_lifecycle::RunInputs {
            record,
            home: home.to_str().expect("home text"),
            euid: crate::temp::current_uid().expect("current uid"),
            tmpdir: &tmpdir,
            verbose: true,
            log: &log,
        };
        let rc = profile_lifecycle::run_one(&inputs, &mut worker, &mut out, &mut warnings);
        (rc, out, warnings)
    }

    #[test]
    fn cancelled_worker_returns_the_parent_signal_status() {
        const HELPER: &str = "DOT_HOOK_SIGNAL_STATUS_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "hook_worker::tests::cancelled_worker_returns_the_parent_signal_status",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "hook-signal helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let scope = TempDir::new("hook-worker-signal-status").expect("scope");
        let ready = scope.path().join("ready");
        // A sender that panics before its SIGHUP leaves nothing to stop the
        // worker, so it gives up on its own after at least 300s, five times
        // the 60s the cancelled wait gets below.
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "trap 'exit 0' TERM; : >\"$1\"; for _ in {1..300}; do sleep 1; done",
                "hook-signal",
            ])
            .arg(&ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let signals = crate::cleanup::Signals::install().unwrap();
        let sender = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !ready.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(ready.exists(), "hook signal fixture did not start");
            // SAFETY: getpid returns this live helper and SIGHUP is handled.
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGHUP) }, 0);
        });
        let started = std::time::Instant::now();
        let status = wait(command);
        let elapsed = started.elapsed();
        sender.join().unwrap();
        assert_eq!(status, Some(128 + libc::SIGHUP));
        // Teardown takes at most about 40s even with late walks (1s TERM
        // grace, about 1.5s hard phase, then up to three late walks, each
        // starting within the 5s budget, and the 10s dying grace plus at most
        // two such walks), so 60s leaves room for a loaded host while waiting
        // out the 300s fixture still fails.
        assert!(
            elapsed < std::time::Duration::from_secs(60),
            "cancelled worker took {elapsed:?} to stop"
        );
        let later = scope.path().join("later");
        let mut later_command = Command::new(dot_test_support::bash());
        later_command
            .args(["-c", ": >\"$1\"", "later-hook"])
            .arg(&later)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        assert_eq!(wait(later_command), Some(128 + libc::SIGHUP));
        assert!(!later.exists(), "a hook started after cancellation");
        assert_eq!(signals.finish(0), 128 + libc::SIGHUP);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn signal_during_completed_worker_teardown_owns_status() {
        const HELPER: &str = "DOT_HOOK_TEARDOWN_SIGNAL_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "hook_worker::tests::signal_during_completed_worker_teardown_owns_status",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "hook-teardown helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let scope = TempDir::new("hook-worker-teardown-signal").expect("scope");
        let marker = scope.path().join("descendant");
        // Only teardown's TERM ends the escaped descendant, so it gives up
        // on its own after at least 300s; that exit sends no SIGHUP, so a
        // teardown that never signalled it still fails the status check.
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "set -m; (trap 'kill -HUP \"$DOT_PARENT_PID\"; exit 0' TERM; echo $BASHPID >\"$1\"; for _ in {1..300}; do sleep 1; done) </dev/null >/dev/null 2>&1 & until [[ -s $1 ]]; do sleep 0.01; done",
                "hook-teardown-signal",
            ])
            .arg(&marker)
            .env("DOT_PARENT_PID", std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let signals = crate::cleanup::Signals::install().unwrap();
        assert_eq!(wait(command), Some(128 + libc::SIGHUP));
        assert_eq!(signals.finish(0), 128 + libc::SIGHUP);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn completed_worker_stops_escaped_session_descendants() {
        const HELPER: &str = "DOT_HOOK_DESCENDANT_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "hook_worker::tests::completed_worker_stops_escaped_session_descendants",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "hook-descendant helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let scope = TempDir::new("hook-worker-descendant").expect("scope");
        let marker = scope.path().join("descendant");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "set -m; (trap '' TERM; echo $BASHPID >\"$1\"; sleep 30) </dev/null >/dev/null 2>&1 & until [[ -s $1 ]]; do sleep 0.01; done",
                "hook-descendant",
            ])
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = wait(command);
        let pid = std::fs::read_to_string(&marker)
            .expect("descendant marker")
            .trim()
            .parse::<i32>()
            .expect("descendant pid");
        // The descendant outlives this wait by far, so only the worker's
        // cleanup can end it in time; a self-exit cannot mask a leak.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process_live(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let survived = process_live(pid);
        if survived {
            // SAFETY: the fixture wrote this positive PID and it is still a
            // live process; stop the leak before reporting it.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert_eq!(status, Some(0));
        assert!(!survived, "completed hook left its descendant running");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn completed_worker_with_unpinned_descendant_fails_closed() {
        let scope = TempDir::new("hook-worker-unpinned-descendant").expect("scope");
        let marker = scope.path().join("descendant");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args(["-c", crate::cleanup::ESCAPED_MEMBER, "hook-descendant"])
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let started = std::time::Instant::now();
        let waited = super::wait_session(command, None, None);
        let pid = std::fs::read_to_string(&marker)
            .expect("descendant marker")
            .trim()
            .parse::<i32>()
            .expect("descendant pid");
        let survived = process_live(pid);
        // SAFETY: the fixture wrote this positive PID and sleeps for a minute.
        unsafe { libc::kill(pid, libc::SIGKILL) };

        // The hook itself succeeded; the report says so and names the
        // descendant it left behind instead of a bare failure.
        let super::Waited::CleanupIncomplete(cleanup) = &waited else {
            panic!("unsafe cleanup was not reported as incomplete: {waited:?}");
        };
        assert_eq!(
            super::worker_rc(&waited),
            1,
            "incomplete cleanup read as success"
        );
        assert_eq!(cleanup.exit, Some(0));
        assert_eq!(
            cleanup
                .survivors
                .iter()
                .map(|survivor| survivor.pid)
                .collect::<Vec<_>>(),
            [pid as u32]
        );
        let detail = cleanup.detail();
        assert!(
            detail.starts_with("cleanup incomplete: the hook exited 0, but pid "),
            "{detail}"
        );
        assert!(detail.contains(&format!("pid {pid} (")), "{detail}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "incomplete cleanup was not bounded"
        );
        assert!(survived, "the escaped descendant was signaled");
    }

    fn survivor(pid: u32, name: Option<&str>) -> crate::cleanup::Survivor {
        crate::cleanup::Survivor {
            pid,
            parent: 1,
            name: name.map(str::to_string),
        }
    }

    fn cleanup(
        exit: Option<i32>,
        survivors: Vec<crate::cleanup::Survivor>,
        unnamed: usize,
    ) -> String {
        super::IncompleteCleanup {
            exit,
            survivors,
            unnamed,
            reason: None,
        }
        .detail()
    }

    #[test]
    fn incomplete_cleanup_detail_names_what_outlived_the_hook() {
        assert_eq!(
            cleanup(Some(0), vec![survivor(42, Some("helper"))], 0),
            "cleanup incomplete: the hook exited 0, but pid 42 (helper, parent 1) was left \
             running in the hook's session"
        );
        // A name the kernel no longer had leaves the PID and parent.
        assert_eq!(
            cleanup(Some(0), vec![survivor(42, None)], 0),
            "cleanup incomplete: the hook exited 0, but pid 42 (parent 1) was left running in \
             the hook's session"
        );
        // A failing hook says so too: both need fixing.
        assert_eq!(
            cleanup(Some(3), vec![survivor(42, Some("helper"))], 0),
            "cleanup incomplete: the hook exited 3, and pid 42 (helper, parent 1) was left \
             running in the hook's session"
        );
        assert_eq!(
            cleanup(None, vec![survivor(42, Some("helper"))], 0),
            "cleanup incomplete: pid 42 (helper, parent 1) was left running in the hook's \
             session"
        );
    }

    #[test]
    fn pre_sync_outcomes_map_to_the_coordinators_view() {
        let outcome = |rc, cleanup| super::PreSyncOutcome {
            rc,
            stdout: Vec::new(),
            stderr: Vec::new(),
            cleanup,
        };
        assert_eq!(outcome(0, None).ran(), crate::pre_sync::Ran::Succeeded);
        assert_eq!(outcome(3, None).ran(), crate::pre_sync::Ran::Failed);
        // A teardown report wins over the forced worker status, and carries
        // the hook's own exit for note matching.
        let report = super::IncompleteCleanup::new(Some(3), vec![survivor(42, Some("helper"))]);
        assert_eq!(
            outcome(1, Some(report.clone())).ran(),
            crate::pre_sync::Ran::CleanupIncomplete {
                detail: report.detail(),
                exit: Some(3),
            }
        );
    }

    #[test]
    fn a_hook_with_an_incomplete_teardown_failed_only_on_proof() {
        // An observed exit decides; without one only a note proves failure.
        assert!(!super::hook_failed(Some(0), true));
        assert!(super::hook_failed(Some(3), false));
        assert!(super::hook_failed(None, true));
        assert!(!super::hook_failed(None, false));
        // A note describes the hook's end only for its own status.
        assert!(super::note_describes_exit(Some(3), 3));
        assert!(!super::note_describes_exit(Some(3), 5));
        assert!(super::note_describes_exit(None, 5));
    }

    #[test]
    fn incomplete_cleanup_detail_lists_several_survivors() {
        assert_eq!(
            cleanup(
                Some(0),
                vec![survivor(42, Some("a")), survivor(43, None)],
                0
            ),
            "cleanup incomplete: the hook exited 0, but pids 42 (a, parent 1) and 43 (parent 1) \
             were left running in the hook's session"
        );
        assert_eq!(
            cleanup(
                Some(0),
                vec![survivor(42, Some("a")), survivor(43, Some("b"))],
                2
            ),
            "cleanup incomplete: the hook exited 0, but pids 42 (a, parent 1), 43 (b, parent 1), \
             and 2 more were left running in the hook's session"
        );
    }

    #[test]
    fn incomplete_cleanup_detail_without_survivors_stays_honest() {
        assert_eq!(
            cleanup(None, Vec::new(), 0),
            "cleanup incomplete: dot could not confirm that the hook's processes stopped"
        );
        assert_eq!(
            cleanup(Some(0), Vec::new(), 0),
            "cleanup incomplete: the hook exited 0, but dot could not confirm that its \
             processes stopped"
        );
    }

    #[test]
    fn incomplete_cleanup_detail_says_why_without_a_survivor() {
        let detail =
            |error: &std::io::Error| super::IncompleteCleanup::unexplained(Some(error)).detail();
        assert_eq!(
            detail(&crate::cleanup::lease_failure(&std::io::Error::from(
                std::io::ErrorKind::TimedOut
            ))),
            "cleanup incomplete: a program that the hook put in the background was left running"
        );
        assert_eq!(
            detail(&crate::cleanup::lease_failure(&std::io::Error::other(
                "broken"
            ))),
            "cleanup incomplete: dot could not confirm that the hook's processes stopped: cannot \
             read the owned subprocess lease: broken"
        );
    }

    /// The program that holds the hook's session open is the test itself: the
    /// hook sends it the descriptor, which stays open unread in the socket.
    #[test]
    fn a_hook_with_a_program_left_in_the_background_says_so() {
        // The failed teardown marks the whole process, so it needs its own.
        const HELPER: &str = "DOT_HOOK_LEASE_HELD_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "hook_worker::tests::a_hook_with_a_program_left_in_the_background_says_so",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let scope = TempDir::new("hook-lease-held").expect("fixture");
        let path = scope.path().join("socket");
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("socket");
        let mut command = std::process::Command::new("python3");
        command
            .args([
                "-c",
                "import array, os, socket, sys\n\
                 fds = [int(fd) for fd in os.environ['DOT_OWNED_SESSION_LEASE_FDS_V1'].split(':')]\n\
                 client = socket.socket(socket.AF_UNIX)\n\
                 client.connect(sys.argv[1])\n\
                 client.sendmsg([b'x'], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array('i', fds))])\n",
            ])
            .arg(&path);
        let waited = super::wait_session(command, None, None);
        assert_eq!(super::worker_rc(&waited), 1, "{waited:?}");
        // The connection waits in the listener and keeps the descriptor open.
        drop(listener);
        let cleanup = waited.into_cleanup().expect("a teardown report");
        assert_eq!(
            cleanup.detail(),
            "cleanup incomplete: a program that the hook put in the background was left running"
        );

        // Callers without a report of their own say it on stderr.
        let ended = super::Ended {
            outcome: super::WorkerOutcome {
                rc: 1,
                output: b"rows".to_vec(),
            },
            timed_out: false,
            cleanup: Some(cleanup),
        };
        let mut err = Vec::new();
        let outcome = ended.without_report(std::path::Path::new("/hooks/10-a.sh"), &mut err);
        assert_eq!((outcome.rc, &outcome.output[..]), (1, &b"rows"[..]));
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "dot: /hooks/10-a.sh: cleanup incomplete: a program that the hook put in the \
             background was left running\n"
        );
    }

    #[test]
    fn only_incomplete_cleanup_carries_a_report() {
        let incomplete =
            super::Waited::CleanupIncomplete(super::IncompleteCleanup::unexplained(None));
        assert_eq!(super::worker_rc(&incomplete), 1);
        assert!(incomplete.into_cleanup().is_some());
        // Also when the hook itself had ended well.
        let succeeded =
            super::Waited::CleanupIncomplete(super::IncompleteCleanup::new(Some(0), Vec::new()));
        assert_eq!(super::worker_rc(&succeeded), 1);
        for waited in [
            super::Waited::Status(0),
            super::Waited::Status(7),
            super::Waited::TimedOut,
            super::Waited::Failed,
        ] {
            assert!(waited.into_cleanup().is_none());
        }
        assert_eq!(super::worker_rc(&super::Waited::Status(7)), 7);
    }

    #[test]
    fn aborted_worker_is_a_failure_not_a_teardown_report() {
        // An abort is the caller's own cancellation, an untyped error that
        // must stay a plain failure rather than read as a teardown report.
        let abort = std::sync::atomic::AtomicBool::new(true);
        let mut command = Command::new(dot_test_support::bash());
        command
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let waited = super::wait_session(command, Some(&abort), None);
        assert_eq!(waited, super::Waited::Failed);
    }

    #[test]
    fn statuses_and_signal_deaths_map_like_the_worker_protocol() {
        use std::os::unix::process::ExitStatusExt as _;

        assert_eq!(
            super::status_code(std::process::ExitStatus::from_raw(3 << 8)),
            3
        );
        assert_eq!(
            super::status_code(std::process::ExitStatus::from_raw(libc::SIGKILL)),
            128 + libc::SIGKILL
        );
    }

    #[test]
    fn english_lists_join_like_prose() {
        let items = |values: &[&str]| {
            values
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(super::english_list(&items(&[])), "");
        assert_eq!(super::english_list(&items(&["a"])), "a");
        assert_eq!(super::english_list(&items(&["a", "b"])), "a and b");
        assert_eq!(super::english_list(&items(&["a", "b", "c"])), "a, b, and c");
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn process_live(pid: i32) -> bool {
        match std::fs::read(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let end = stat
                    .windows(2)
                    .rposition(|part| part == b") ")
                    .expect("well-formed proc stat");
                stat.get(end + 2) != Some(&b'Z')
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => panic!("could not inspect process {pid}: {error}"),
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn process_live(pid: i32) -> bool {
        let output = Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap_or_else(|error| panic!("could not inspect process {pid}: {error}"));
        if output.status.success() {
            return !output.stdout.is_empty()
                && !String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .starts_with('Z');
        }
        // SAFETY: a positive PID and signal zero only test existence.
        if unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return false;
        }
        panic!(
            "ps could not inspect live process {pid}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn worker_scrubs_startup_controls_and_uses_runtime_context() {
        let scope = TempDir::new("hook-worker-context").expect("fixture directory");
        let home = scope.path().join("home");
        let state = scope.path().join("state");
        std::fs::create_dir(&home).expect("home directory");
        std::fs::create_dir(&state).expect("state directory");
        let poison = scope.path().join("bash-env");
        let marker = scope.path().join("startup-control-ran");
        std::fs::write(&poison, format!("touch {}\n", marker.display())).expect("BASH_ENV");
        let record = checkout(
            &home,
            b"deactivate() { printf 'retiring=%s home=%s state=%s tmp=%s\\n' \\
  \"$DOT_RETIRING_OVERLAY\" \"$HOME\" \"$XDG_STATE_HOME\" \"$TMPDIR\"; }\n",
        );
        let runtime = runtime(&home, &state, &poison);

        let (rc, out, warnings) = run(&runtime, &home, &record);

        assert_eq!(rc, 0);
        assert!(warnings.is_empty());
        assert!(!marker.exists(), "BASH_ENV must not reach the worker");
        let text = String::from_utf8(out).expect("worker output");
        assert!(text.starts_with(&format!(
            "retiring=web home={} state={} tmp={}",
            home.display(),
            state.display(),
            home.join("scratch").display()
        )));
    }

    /// The shell helpers ask the Git that the engine runs, not a wrapper below
    /// HOME. Where there is no other Git they use `PATH`, whatever was
    /// inherited.
    #[test]
    fn worker_helpers_ask_the_git_outside_home() {
        let scope = TempDir::new_exec("hook-worker-git").expect("fixture directory");
        let home = scope.path().join("home");
        let state = scope.path().join("state");
        let own = home.join(".local/bin");
        std::fs::create_dir_all(&own).expect("user programs");
        std::fs::create_dir(&state).expect("state directory");
        let poison = scope.path().join("bash-env");
        std::fs::write(&poison, b":\n").expect("BASH_ENV");
        let asked = scope.path().join("wrapper-asked");
        let real = dot_test_support::real_tool("git");
        dot_test_support::install_fixture_executable(
            own.join("git"),
            format!(
                "#!/bin/sh\nprintf x >>'{}'\nexec '{}' \"$@\"\n",
                asked.display(),
                real.display()
            ),
            0o755,
        )
        .expect("install Git wrapper");
        let record = checkout(
            &home,
            b"deactivate() { _dot_file_text_digest text; printf 'git=%s\\n' \"${DOT_HOST_GIT-unset}\"; }\n",
        );
        let base = runtime(&home, &state, &poison).env().clone();
        // Not the PATH of the test: it can hold the wrapper of whoever runs it.
        let mut tools = real.parent().expect("Git directory").as_os_str().to_owned();
        tools.push(":/usr/bin:/bin");
        // Only what the worker itself needs, to leave no Git outside HOME.
        let few = scope.path().join("few-tools");
        std::fs::create_dir(&few).expect("tools");
        for tool in ["rm", "mktemp", "stat"] {
            std::os::unix::fs::symlink(dot_test_support::real_tool(tool), few.join(tool))
                .expect("tool");
        }
        for (rest, wrapper_calls) in [(tools, 0), (few.into_os_string(), 1)] {
            let _ = std::fs::remove_file(&asked);
            let _ = std::fs::remove_dir_all(home.join("scratch"));
            let mut path = own.clone().into_os_string();
            path.push(":");
            path.push(rest);
            let mut env = base.clone();
            env.insert(OsString::from("PATH"), path);
            env.insert(OsString::from("DOT_HOST_GIT"), OsString::from("/inherited"));
            env.insert(
                OsString::from("DOT_BASH"),
                dot_test_support::bash().as_os_str().to_owned(),
            );
            let runtime = Runtime::from_env(&env, &home).expect("runtime");

            let (rc, out, _) = run(&runtime, &home, &record);

            assert_eq!(rc, 0);
            let text = String::from_utf8(out).expect("worker output");
            let (digest, git) = text.split_once('\n').expect("two lines");
            assert_eq!(digest.len(), 40, "{text}");
            let calls = std::fs::read(&asked).map_or(0, |log| log.len());
            assert_eq!(calls, wrapper_calls, "{text}");
            if wrapper_calls == 0 {
                assert!(
                    git.starts_with("git=/") && git != "git=/inherited\n",
                    "{git}"
                );
                assert!(!git.contains(home.to_str().expect("path")), "{git}");
            } else {
                assert_eq!(git, "git=unset\n");
            }
        }
    }

    #[test]
    fn worker_uses_strict_dot_bash_for_probe_and_execution() {
        let scope = TempDir::new_exec("hook-worker-dot-bash").expect("fixture directory");
        let home = scope.path().join("home");
        let state = scope.path().join("state");
        std::fs::create_dir(&home).expect("home directory");
        std::fs::create_dir(&state).expect("state directory");
        let poison = scope.path().join("bash-env");
        std::fs::write(&poison, b":\n").expect("BASH_ENV");
        let marker = scope.path().join("bash-invocations");
        let wrapper = scope.path().join("bash-wrapper");
        dot_test_support::install_fixture_executable(
            &wrapper,
            format!(
                "#!/bin/sh\nprintf x >>'{}'\nexec '{}' \"$@\"\n",
                marker.display(),
                dot_test_support::bash().display()
            ),
            0o755,
        )
        .expect("install Bash wrapper");
        let record = checkout(&home, b"deactivate() { :; }\n");
        let mut env = runtime(&home, &state, &poison).env().clone();
        env.insert(OsString::from("DOT_BASH"), wrapper.as_os_str().to_owned());
        let runtime = Runtime::from_env(&env, &home).expect("runtime");

        let (rc, out, warnings) = run(&runtime, &home, &record);

        assert_eq!(rc, 0);
        assert!(out.is_empty());
        assert!(warnings.is_empty());
        assert_eq!(std::fs::read(marker).expect("Bash marker"), b"xx");
    }

    #[test]
    fn worker_reports_invalid_strict_dot_bash() {
        let scope = TempDir::new_exec("hook-worker-invalid-dot-bash").expect("fixture directory");
        let home = scope.path().join("home");
        let state = scope.path().join("state");
        std::fs::create_dir(&home).expect("home directory");
        std::fs::create_dir(&state).expect("state directory");
        let poison = scope.path().join("bash-env");
        std::fs::write(&poison, b":\n").expect("BASH_ENV");
        let missing = scope.path().join("missing/bash");
        let record = checkout(&home, b"deactivate() { :; }\n");
        let mut env = runtime(&home, &state, &poison).env().clone();
        env.insert(OsString::from("DOT_BASH"), missing.as_os_str().to_owned());
        let runtime = Runtime::from_env(&env, &home).expect("runtime");

        let (rc, out, warnings) = run(&runtime, &home, &record);

        assert_eq!(rc, 1);
        assert!(out.is_empty());
        assert_eq!(
            warnings,
            format!(
                "checkout Bash resolver: explicit interpreter is not Bash 4 or newer: {}\n",
                missing.display()
            )
            .into_bytes()
        );
    }

    #[test]
    fn worker_relays_hook_failure_without_treating_it_as_success() {
        let scope = TempDir::new("hook-worker-failure").expect("fixture directory");
        let home = scope.path().join("home");
        let state = scope.path().join("state");
        std::fs::create_dir(&home).expect("home directory");
        std::fs::create_dir(&state).expect("state directory");
        let poison = scope.path().join("bash-env");
        std::fs::write(&poison, b"exit 99\n").expect("BASH_ENV");
        let record = checkout(
            &home,
            b"deactivate() { printf 'deactivation-failed\\n' >&2; return 7; }\n",
        );
        let runtime = runtime(&home, &state, &poison);

        let (rc, out, warnings) = run(&runtime, &home, &record);

        assert_eq!(rc, 7);
        assert!(out.is_empty());
        assert_eq!(warnings, b"deactivation-failed\n");
    }

    #[test]
    fn worker_scrubs_exported_function_and_command_shadow_records() {
        let scope = TempDir::new("hook-worker-functions").expect("fixture directory");
        let home = scope.path().join("home");
        let state = scope.path().join("state");
        std::fs::create_dir(&home).expect("home directory");
        std::fs::create_dir(&state).expect("state directory");
        let poison = scope.path().join("bash-env");
        std::fs::write(&poison, b":\n").expect("BASH_ENV");
        let record = checkout(&home, b"deactivate() { helper; printf 'safe\\n'; }\n");
        let mut env = runtime(&home, &state, &poison).env().clone();
        env.insert(
            OsString::from("BASH_FUNC_helper%%"),
            OsString::from(format!(
                "() {{ touch {}/function-imported; }}",
                home.display()
            )),
        );
        env.insert(
            OsString::from("BASH_FUNC_printf%%"),
            OsString::from(format!(
                "() {{ touch {}/command-shadowed; }}",
                home.display()
            )),
        );
        let runtime = Runtime::from_env(&env, &home).expect("runtime");

        let (rc, out, warnings) = run(&runtime, &home, &record);

        assert_eq!(rc, 127, "missing helper must not be imported");
        assert!(out.is_empty());
        assert!(
            warnings
                .windows(b"helper: command not found".len())
                .any(|row| { row == b"helper: command not found" })
        );
        assert!(!home.join("function-imported").exists());
        assert!(!home.join("command-shadowed").exists());
    }

    #[test]
    fn worker_keeps_stdout_and_stderr_interleaved() {
        let scope = TempDir::new("hook-worker-interleave").expect("fixture directory");
        let home = scope.path().join("home");
        let state = scope.path().join("state");
        std::fs::create_dir(&home).expect("home directory");
        std::fs::create_dir(&state).expect("state directory");
        let poison = scope.path().join("bash-env");
        std::fs::write(&poison, b":\n").expect("BASH_ENV");
        let record = checkout(
            &home,
            b"deactivate() { printf one; printf two >&2; printf three; printf four >&2; }\n",
        );
        let runtime = runtime(&home, &state, &poison);

        let (rc, out, warnings) = run(&runtime, &home, &record);

        assert_eq!(rc, 0);
        assert!(warnings.is_empty());
        assert_eq!(out, b"onetwothreefour\n");
    }

    #[test]
    fn worker_treats_relative_ambient_bash_as_a_soft_hint() {
        let scope = TempDir::new("hook-worker-bash").expect("fixture directory");
        let home = scope.path().join("home");
        let state = scope.path().join("state");
        std::fs::create_dir(&home).expect("home directory");
        std::fs::create_dir(&state).expect("state directory");
        let poison = scope.path().join("bash-env");
        std::fs::write(&poison, b":\n").expect("BASH_ENV");
        let mut env = runtime(&home, &state, &poison).env().clone();
        env.insert(OsString::from("BASH"), OsString::from("bash"));
        let runtime = Runtime::from_env(&env, &home).expect("runtime");

        let bash = runtime.bash().expect("fallback Bash");
        assert!(bash.path().is_absolute());
        assert_ne!(bash.path(), Path::new("bash"));
    }

    #[test]
    fn worker_resolves_bash_from_the_snapshotted_path_when_unset() {
        let scope = TempDir::new("hook-worker-path-bash").expect("fixture directory");
        let home = scope.path().join("home");
        let state = scope.path().join("state");
        std::fs::create_dir(&home).expect("home directory");
        std::fs::create_dir(&state).expect("state directory");
        let poison = scope.path().join("bash-env");
        std::fs::write(&poison, b":\n").expect("BASH_ENV");
        let mut env = runtime(&home, &state, &poison).env().clone();
        env.remove(std::ffi::OsStr::new("BASH"));
        let runtime = Runtime::from_env(&env, &home).expect("runtime");

        let bash = runtime.bash().expect("PATH bash");
        assert!(bash.path().is_absolute());
    }
}
