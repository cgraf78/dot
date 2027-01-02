//! `_pull_repo` and `_pull_base` (`lib/dot/repos/pull.sh`): the
//! logged pull with conflict-backup retry, and the base
//! orchestrator built on it.
//!
//! The implementation stays MSRV-clean (Rust 1.85): no let-chains, no
//! `Command::envs`.

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::cleanup::Registry;
use crate::log::Log;
use crate::pull_reason::{Kept, Reason};
use crate::repos_base::Base;
use crate::repos_config::has_upstream;
use crate::repos_overlays::{DestinationInputs, QuarantineInputs};
use crate::repos_pull_backup::{BackupConflictsInputs, backup_pull_conflicts};
use crate::repos_pull_edits::{LocalEdits, settle_interrupted};
use crate::repos_pull_links::SuspendedLinks;
use crate::repos_pull_normalize::{normalize_updated_paths, snapshot_updated_path_parents};
use crate::repos_pull_queries::{
    CandidateEnv, accept_current_generation, candidate_config_problem, repo_head, repo_head_is,
    validate_candidate_tree,
};
use crate::repos_pull_support::prepare_base_upstream;
use crate::temp::{MoveCache, MoveTool, read_umask};

/// Allocation counter behind [`logfile_create`].
static LOG_COUNTER: AtomicU64 = AtomicU64::new(0);

/// `_logfile_create`: allocate an empty private scratch log under
/// `${TMPDIR:-/tmp}`. `None` mirrors the silenced mktemp failure; the pull
/// then streams without a log.
fn logfile_create() -> Option<PathBuf> {
    let dir = std::env::var_os("TMPDIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    for _ in 0..100 {
        let serial = LOG_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("dot.{}.{serial:016x}.log", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        if options.open(&path).is_ok() {
            return Some(path);
        }
    }
    None
}

/// Inputs for [`pull_repo`], replacing the shell's backup-root plus
/// command argv with explicit values. The backup context mirrors
/// [`BackupConflictsInputs`] minus its log path, which the pull
/// allocates itself like `_logfile_create` does.
pub struct PullRepoInputs<'a> {
    /// Client `$HOME`: the backup parent.
    pub home: &'a str,
    /// Backup root holding the conflicting paths (`$1`).
    pub root: &'a str,
    /// Base checkout for the installed-link restore walk.
    pub base: &'a Base,
    /// Quarantine support (`None` backs everything as user data).
    pub quarantine: Option<QuarantineInputs>,
    /// Overlay records (`OVERLAYS`) for the restore walk.
    pub overlays: &'a [String],
    /// Reserved-roots environment for destination resolution.
    pub dest: &'a DestinationInputs,
    /// Selected manifest (`$DOT_OVERLAY_MANIFEST`).
    pub manifest: &'a str,
    /// Legacy manifest (`$DOT_OVERLAY_LEGACY_MANIFEST`).
    pub legacy_manifest: &'a str,
    /// Caller uid for the private record writer.
    pub euid: u32,
    /// Sanitized Git source root for fingerprints.
    pub source_root: &'a Path,
    /// Base for the legacy-hash throwaway repository.
    pub tmp: &'a Path,
    /// Probed move tool for the restore walk.
    pub tool: &'a MoveTool,
    /// Full pull command argv (git prefix plus pull arguments).
    pub command: &'a [OsString],
    /// Cron mode (`$DOT_QUIET`): append `--quiet`.
    pub quiet: bool,
    /// Verbose mode (`$DOT_VERBOSE`): show the log on success too.
    pub verbose: bool,
    /// Logger for the dim log dump and backup warnings.
    pub log: &'a Log,
}

/// Captured pull run into `log` (stdout and stderr through one shared
/// handle, like `>"$log" 2>&1`) with the locale pinned per invocation: `_pull_cmd` sets `LC_ALL=C` around
/// every git run so the conflict detector and the quiet-output
/// filter match literal English, and the shared runner takes a bare
/// argv with inherited environment. Ticks stay with the worker
/// layer, which owns the progress stage; this leaf always runs
/// unticked, like the shell with no live UI.
fn run_pull_to_log(log: &Path, argv: &[OsString]) -> i32 {
    let file = match std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .create(true)
        .open(log)
    {
        Ok(file) => file,
        Err(_) => return 127,
    };
    let stream = match file.try_clone() {
        Ok(stream) => stream,
        Err(_) => return 127,
    };
    let Some((program, args)) = argv.split_first() else {
        return 127;
    };
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(file))
        .stderr(std::process::Stdio::from(stream));
    crate::cleanup::run_session_status(command, crate::cleanup::LingerPolicy::Detach)
}

/// Streaming pull without a log, like the `_logfile_create`
/// fallback running `_pull_cmd`: inherited stdio, pinned locale,
/// exit code (127 when spawning fails).
fn run_streaming(argv: &[OsString]) -> i32 {
    let Some((program, args)) = argv.split_first() else {
        return 127;
    };
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    crate::cleanup::run_foreground_status(command)
}

/// Whether a pull-log line is filtered from the visible dump, like
/// the `sed` deletions for `Already up to date.` and `Current
/// branch ... is up to date.`.
fn is_up_to_date_noise(line: &str) -> bool {
    line == "Already up to date."
        || (line.starts_with("Current branch ") && line.ends_with(" is up to date."))
}

/// `_pull_repo`: run the pull command into a log, back conflicting
/// untracked files up and retry once on failure, dim the visible
/// remainder when loud, and remove the log. Fails with the cause that
/// Git named. The dim dump goes to `out` (the shell's stdout) and backup
/// warnings to `warnings` (its stderr).
pub fn pull_repo(
    inputs: &PullRepoInputs<'_>,
    moves: &mut MoveCache,
    out: &mut dyn Write,
    warnings: &mut dyn Write,
) -> Result<(), Reason> {
    let mut argv: Vec<OsString> = inputs.command.to_vec();
    if inputs.quiet {
        argv.push(OsString::from("--quiet"));
    }
    let result = |rc: i32, said: &str| match rc {
        0 => Ok(()),
        _ => Err(Reason::from_git(said, NO_REBASE)),
    };
    let Some(log) = logfile_create() else {
        return result(run_streaming(&argv), "");
    };
    let mut rc = run_pull_to_log(&log, &argv);
    if crate::cleanup::received_signal().is_some() {
        let mut cleanup = Registry::new();
        let _ = cleanup.remove_path(&log);
        return result(rc, "");
    }
    if rc != 0 {
        let backup = BackupConflictsInputs {
            home: inputs.home,
            root: inputs.root,
            pull_log: &log,
            base: inputs.base,
            quarantine: inputs.quarantine.clone(),
            overlays: inputs.overlays,
            dest: inputs.dest,
            manifest: inputs.manifest,
            legacy_manifest: inputs.legacy_manifest,
            euid: inputs.euid,
            source_root: inputs.source_root,
            tmp: inputs.tmp,
            log: inputs.log,
            tool: inputs.tool,
        };
        if backup_pull_conflicts(&backup, moves, warnings).succeeded {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&log);
            rc = run_pull_to_log(&log, &argv);
        }
    }
    let loud = !inputs.quiet
        && std::fs::metadata(&log).is_ok_and(|meta| meta.len() > 0)
        && (inputs.verbose || rc != 0);
    if loud {
        if let Ok(content) = std::fs::read_to_string(&log) {
            // Git's own lines, indented under the Repos stage like any child
            // output (empty lines stay empty).
            let indent = String::from_utf8_lossy(crate::progress_ui::CHILD_OUTPUT_INDENT);
            let visible: Vec<String> = content
                .lines()
                .filter(|line| !is_up_to_date_noise(line))
                .map(|line| {
                    if line.is_empty() {
                        String::new()
                    } else {
                        format!("{indent}{line}")
                    }
                })
                .collect();
            if !visible.is_empty() {
                inputs.log.dim(out, &visible.join("\n"));
            }
        }
    }
    // Quiet runs show nothing of it, so this is the last chance to say why.
    let said = match rc {
        0 => Vec::new(),
        _ => std::fs::read(&log).unwrap_or_default(),
    };
    let mut cleanup = Registry::new();
    let _ = cleanup.remove_path(&log);
    result(rc, &String::from_utf8_lossy(&said))
}

/// Why a pull failed, where no program said it. The warning beside each failure
/// tells more; under cron it can be shown once only, while a record needs the
/// reason every time.
pub(crate) const NO_FETCH: &str = "the upstream could not be fetched";
pub(crate) const NO_UPSTREAM: &str = "it has no upstream that can be fetched";
const NO_REBASE: &str = "git rebase failed without a message";
pub(crate) const UNABORTED: &str = "a dot rebase is still in progress";
pub(crate) const REPEATED: &str = "the rebase onto the upstream failed on an earlier run";
pub(crate) const LOCAL_GENERATION: &str =
    "the checkout failed validation or changed during the update";
pub(crate) const CANDIDATE: &str = "the new commit failed validation";
pub(crate) const FOLDERS: &str = "the folders of updated files could not be read";
pub(crate) const MOVED: &str = "the checkout changed during the update";
pub(crate) const NOT_NORMALIZED: &str = "the updated files could not be verified";

/// `-c` override for every rebase and `rebase --abort` dot runs.
/// Replaying already-committed local commits onto upstream is not a
/// new commit, but git still runs `prepare-commit-msg` (and
/// `pre-rebase`, `post-rewrite`, `post-checkout`) for it. A commit
/// gate selected through a global `core.hooksPath` then fails the
/// unattended pull, and every cycle checks upstream out in the work
/// tree only to hard-reset it. dot installs no hooks and its pull has
/// no hook dependency: none is needed to converge a checkout on
/// upstream (LFS content arrives through filters, which still run).
/// The override also skips repo-local hooks, such as a user's
/// `pre-rebase` guard, for dot's own rebase only.
pub(crate) const NO_HOOKS: [&str; 2] = ["-c", "core.hooksPath=/dev/null"];

/// Full argv for the unattended rebase onto the resolved `upstream`
/// tip, with hooks disabled. It never stashes, whatever the user has
/// configured: Git refuses if an edit turns up at the last moment (see
/// [`crate::repos_pull_edits`]). `prefix` carries
/// the topology flags (`--git-dir=`/`--work-tree=` or `-C <path>`).
pub(crate) fn rebase_command(
    prefix: &[OsString],
    upstream: &str,
    extra_args: &[OsString],
) -> Vec<OsString> {
    let mut command = vec![crate::init_client_identity::host_git_program()];
    command.extend(NO_HOOKS.iter().map(OsString::from));
    command.extend(prefix.iter().cloned());
    command.push(OsString::from("rebase"));
    command.push(OsString::from("--no-autostash"));
    command.push(OsString::from(upstream));
    command.extend(extra_args.iter().cloned());
    command
}

/// Full argv to move a checkout of `branch` with local edits forward to
/// `upstream`, like [`rebase_command`]. Git refuses to touch an edited file. The
/// options overrule the user's settings for merges of their own. With the
/// strategy `ours` there, Git would even record the update without its files.
/// The one against stashing is a setting, because an older Git does not know its
/// option.
pub(crate) fn fast_forward_command(
    prefix: &[OsString],
    branch: &str,
    upstream: &str,
) -> Vec<OsString> {
    let mut command = vec![crate::init_client_identity::host_git_program()];
    command.extend(NO_HOOKS.iter().map(OsString::from));
    let own = format!("branch.{branch}.mergeOptions=");
    let settings = ["merge.autoStash=false", "pull.twohead=recursive", &own];
    for setting in settings {
        command.extend(["-c", setting].iter().map(OsString::from));
    }
    command.extend(prefix.iter().cloned());
    let merge = [
        "merge",
        "--ff-only",
        "--commit",
        "--no-squash",
        "--no-verify-signatures",
        "--no-stat",
    ];
    command.extend(merge.iter().map(OsString::from));
    command.push(OsString::from(upstream));
    command
}

/// `git rebase --abort` under `prefix` with hooks disabled, so the
/// same hooks that could fail the rebase cannot fail its cleanup.
fn abort_rebase(prefix: &[OsString]) {
    let mut hookless: Vec<OsString> = NO_HOOKS.iter().map(OsString::from).collect();
    hookless.extend(prefix.iter().cloned());
    let _ = crate::repos_base::run_git(&hookless, &["rebase", "--abort"]);
}

/// A copy-pasteable `git` command for this checkout, for warnings.
/// Agents and users otherwise run a bare `git rebase --abort` in the
/// wrong directory; the base needs its separate git dir and work
/// tree, which `prefix` already spells out.
pub(crate) fn git_hint(prefix: &[OsString], args: &str) -> String {
    crate::repos_pull_support::quote_command(&git_command(prefix, args))
}

/// The bare command [`git_hint`] quotes, for steps that chain several.
pub(crate) fn git_command(prefix: &[OsString], args: &str) -> String {
    let mut words = vec!["git".to_string()];
    words.extend(
        prefix
            .iter()
            .map(|word| crate::repos_pull_support::shell_quote(word.as_bytes())),
    );
    format!("{} {args}", words.join(" "))
}

/// Why a checkout has no `@{u}` although it is not a deliberate
/// no-upstream branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StrandedHead {
    /// dot's own rebase, interrupted (killed or signalled) before it
    /// could finish or abort, was aborted now: the checkout is back
    /// on its branch and the pull continues.
    Healed,
    /// dot's own interrupted rebase was left in progress (`--abort`
    /// failed, or would discard changes): its mid-rebase files are
    /// live, so the pull fails.
    Unhealed,
    /// A merge, rebase, or `git am` session dot did not start (paused
    /// at a conflict, `edit`, or `break`): the user's work in
    /// progress, so the pull warns and skips with rc 0.
    UserSession,
    /// HEAD is detached with no session in progress (a bisect or a
    /// pinned commit): warns and skips with rc 0.
    Detached,
    /// On a branch with an upstream that Git cannot read. Unlike a branch
    /// without one, that is nobody's choice: the pull warns and skips, and
    /// the update counts as degraded, since the checkout gets no more updates.
    LostUpstream,
}

/// A classified stranded checkout plus what its cron warning
/// throttle needs.
pub(crate) struct Stranded {
    /// The classification.
    pub(crate) kind: StrandedHead,
    /// Per-worktree git dir (`None` when unresolvable).
    git_dir: Option<PathBuf>,
    /// State identity for the once-per-state cron warning.
    key: String,
    /// What a [`StrandedHead::LostUpstream`] is, and the step that helps.
    lost: Option<LostUpstream>,
}

impl Stranded {
    /// Classification plus its cron throttle key: the kind and the
    /// current HEAD, so a new commit or a different state warns again.
    fn new(kind: StrandedHead, git_dir: Option<PathBuf>, prefix: &[OsString]) -> Self {
        let key = format!(
            "{kind:?} {}\n",
            crate::repos_pull_queries::repo_head(prefix)
        );
        Self {
            kind,
            git_dir,
            key,
            lost: None,
        }
    }

    /// A checkout with a [`LostUpstream`]. Repairing it need not move HEAD, and
    /// nothing clears the last warning then, so the key has the cause and the
    /// day: cron repeats the warning daily, and tells of a second loss.
    fn without_upstream(lost: LostUpstream, git_dir: Option<PathBuf>) -> Self {
        let day = crate::update_engine::now_secs() / 86_400;
        Self {
            kind: StrandedHead::LostUpstream,
            git_dir,
            key: format!("LostUpstream {day} {}\n", lost.problem),
            lost: Some(lost),
        }
    }

    /// Warning tail naming the state, with a command for this
    /// checkout only where dot owns the fix.
    pub(crate) fn describe(&self, prefix: &[OsString]) -> String {
        match self.kind {
            StrandedHead::Healed => {
                "had an interrupted dot rebase in progress; it was ended, and the update goes on"
                    .to_string()
            }
            StrandedHead::Unhealed => unaborted(prefix),
            StrandedHead::UserSession => format!(
                "has a merge, cherry-pick, revert, rebase, or 'git am' in progress that dot did not start (see {}); pulls are skipped until it finishes",
                git_hint(prefix, "status")
            ),
            StrandedHead::Detached => {
                "has a detached HEAD; pulls are skipped until it is back on a branch".to_string()
            }
            StrandedHead::LostUpstream => {
                let lost = self.lost.as_ref();
                lost.map_or_else(String::new, |lost| {
                    format!("gets no updates: {}; {}", lost.problem, lost.step)
                })
            }
        }
    }

    /// Whether this state fails the pull. A user session and a
    /// detached HEAD skip with rc 0 (optional overlays included), so
    /// the user's own work never fails the update or freezes linking,
    /// hooks, and the provider every cycle.
    pub(crate) fn fails(&self) -> bool {
        self.kind == StrandedHead::Unhealed
    }

    /// Whether to print the warning now. dot-owned states always
    /// warn; the user's own states go through [`throttled`], keyed by
    /// kind and HEAD.
    pub(crate) fn warn_now(&self, quiet: bool) -> bool {
        if matches!(self.kind, StrandedHead::Healed | StrandedHead::Unhealed) {
            return true;
        }
        throttled(self.git_dir.as_deref(), &self.key, quiet)
    }
}

/// Once-per-state gate for warnings about states the user must fix:
/// cron (`quiet`) runs every 30 minutes and mails stderr, so it
/// prints only when `key` differs from the last warned state in
/// [`WARNED_MARKER`]; interactive runs always print. Any printed
/// warning records the key, so an interactive one also covers cron.
pub(crate) fn throttled(git_dir: Option<&Path>, key: &str, quiet: bool) -> bool {
    let Some(dir) = git_dir else {
        return true;
    };
    let path = dir.join(WARNED_MARKER);
    let seen = std::fs::read_to_string(&path).is_ok_and(|text| text == key);
    if !seen {
        // Best effort: without the record, cron simply warns again.
        let _ = std::fs::write(&path, key);
    }
    !(quiet && seen)
}

/// Warning tail for dot's own rebase left in progress (`--abort`
/// failed, a signal stopped dot first, or aborting would discard
/// changes). Its in-flight record stays, so later runs retry the
/// abort while it discards nothing. Only here may dot name the abort
/// command: the rebase is its own.
pub(crate) fn unaborted(prefix: &[OsString]) -> String {
    // Git that was killed leaves its lock, and then no abort works, by hand
    // neither. Another Git may hold it just now, so only the user can tell.
    let lock = absolute_git_dir(prefix)
        .map(|dir| dir.join("index.lock"))
        .filter(|lock| lock.symlink_metadata().is_ok())
        .map(|lock| {
            format!(
                "delete {} if no Git command runs there, then ",
                lock.display()
            )
        })
        .unwrap_or_default();
    format!(
        "has a dot rebase in progress that was not aborted; {lock}run {}, which also undoes uncommitted changes (dot retries the abort itself only while there are none)",
        git_hint(prefix, "rebase --abort")
    )
}

/// Absolute per-worktree git dir under `prefix` (where rebase state
/// lives, including for linked worktrees), or `None` when git fails.
pub(crate) fn absolute_git_dir(prefix: &[OsString]) -> Option<PathBuf> {
    let output = crate::repos_base::run_git(prefix, &["rev-parse", "--absolute-git-dir"])?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let dir = text.trim_end_matches('\n');
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

/// Whether `git_dir` holds rebase state, like git's own status
/// probe: `rebase-merge`, or `rebase-apply` without the `applying`
/// marker that `git am` leaves (an am session is not ours to abort).
fn rebase_state_exists(git_dir: &Path) -> bool {
    let apply = git_dir.join("rebase-apply");
    git_dir.join("rebase-merge").symlink_metadata().is_ok()
        || (apply.symlink_metadata().is_ok() && apply.join("applying").symlink_metadata().is_err())
}

/// Whether `git_dir` holds any operation the user is in the middle
/// of: a rebase, `git am`, merge, cherry-pick, or revert. dot must not
/// rebase over one: a resolved but uncommitted merge has nothing
/// unmerged, yet a rebase would drop `MERGE_HEAD` and with
/// it the merge's second parent.
fn session_exists(git_dir: &Path) -> bool {
    [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "sequencer",
    ]
    .iter()
    .any(|entry| git_dir.join(entry).symlink_metadata().is_ok())
}

/// The rebase state directory replaying exactly `head` onto
/// `upstream` (its `orig-head` and `onto`), if any.
fn state_replaying(dir: &Path, head: &str, upstream: &str) -> Option<PathBuf> {
    let read = |state: &Path, leaf: &str| {
        std::fs::read_to_string(state.join(leaf))
            .map(|text| text.trim().to_string())
            .unwrap_or_default()
    };
    ["rebase-merge", "rebase-apply"]
        .iter()
        .map(|state| dir.join(state))
        .find(|state| read(state, "orig-head") == head && read(state, "onto") == upstream)
}

/// Longest plausible gap between writing [`INFLIGHT_MARKER`] and git
/// writing the rebase's `orig-head` (it looks at the whole work tree
/// first, which can take a while for a large `$HOME`). The small
/// allowance before the record covers coarse filesystem timestamps.
const INFLIGHT_WINDOW: std::time::Duration = std::time::Duration::from_secs(300);
const INFLIGHT_SLACK: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether the in-progress rebase is the one dot recorded in
/// [`INFLIGHT_MARKER`] before running it (and never cleared because
/// dot was killed or signalled). The pair must match exactly, and the
/// rebase must have started right after the record was written: a
/// stale record (dot killed outside the rebase, or its rebase aborted
/// by hand) then never claims a later rebase the user starts over the
/// same pair. `git am` state is never dot's.
fn interrupted_by_dot(dir: &Path) -> bool {
    let marker = dir.join(INFLIGHT_MARKER);
    let Ok(text) = std::fs::read_to_string(&marker) else {
        return false;
    };
    let mut words = text.split_whitespace();
    let (Some(head), Some(upstream), None) = (words.next(), words.next(), words.next()) else {
        return false;
    };
    if !rebase_state_exists(dir) {
        return false;
    }
    let Some(state) = state_replaying(dir, head, upstream) else {
        return false;
    };
    let modified = |path: &Path| path.symlink_metadata().and_then(|meta| meta.modified());
    match (modified(&marker), modified(&state.join("orig-head"))) {
        (Ok(recorded), Ok(started)) => match started.duration_since(recorded) {
            Ok(gap) => gap <= INFLIGHT_WINDOW,
            Err(early) => early.duration() <= INFLIGHT_SLACK,
        },
        _ => false,
    }
}

/// Whether the work tree and index match HEAD. Healing runs
/// `rebase --abort`, which hard-resets: it only runs when that
/// discards nothing, so a user who took over dot's paused rebase and
/// started resolving it keeps that work. Failures read as dirty.
fn checkout_clean(prefix: &[OsString]) -> bool {
    crate::repos_base::run_git(prefix, &["diff", "--quiet", "HEAD", "--"])
        .is_some_and(|output| output.status.success())
}

/// Whether the work tree differs from HEAD only by what Git was writing when it
/// was ended: dot's rebase begins by writing the files of the upstream, and only
/// then moves HEAD. It began without any edit (see [`crate::repos_pull_edits`]),
/// so a file that the upstream changes, and that has the new version, is gone, or
/// is empty, is Git's work: it deletes a file before it writes the new one.
/// Anything else is an edit made since. Failures read as one.
fn holds_only_arriving_files(dir: &Path, prefix: &[OsString]) -> bool {
    let Ok(record) = std::fs::read_to_string(dir.join(INFLIGHT_MARKER)) else {
        return false;
    };
    let Some((head, upstream)) = record.trim_end().split_once(' ') else {
        return false;
    };
    if repo_head(prefix) != head {
        return false;
    }
    // Git replaces the index as a whole, so it is the old or the new one. A
    // third one is the user's.
    let indexed = |version: &str| {
        crate::repos_base::run_git(prefix, &["diff-index", "--cached", "--quiet", version])
            .is_some_and(|output| output.status.success())
    };
    if !indexed(head) && !indexed(upstream) {
        return false;
    }
    let _ = crate::repos_base::run_git(prefix, &["update-index", "-q", "--refresh"]);
    let list = |args: &[&str]| crate::repos_pull_edits::names(prefix, args);
    let differing = ["diff-index", "--name-only", "-z", "--ignore-submodules=all"];
    let arriving = ["diff-tree", "-r", "-z", "--name-only", "--no-renames", head];
    let (Some(differing), Some(arriving), Some(root)) = (
        list(&[&differing[..], &[head]].concat()),
        list(&[&arriving[..], &[upstream]].concat()),
        crate::repos_pull_edits::work_tree(prefix),
    ) else {
        return false;
    };
    differing.iter().all(|path| {
        let live = root
            .join(std::ffi::OsStr::from_bytes(path))
            .symlink_metadata();
        let unfinished = match &live {
            Ok(meta) => meta.is_file() && meta.len() == 0,
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        arriving.contains(path)
            && (unfinished
                || std::str::from_utf8(path)
                    .is_ok_and(|path| crate::repos_dirty::has_version(prefix, upstream, path)))
    })
}

/// Whether the branch has got a commit since dot's rebase was ended before it
/// moved HEAD. `--abort` would set the branch back to where it was.
fn branch_moved_on(dir: &Path, prefix: &[OsString]) -> bool {
    let recorded = std::fs::read_to_string(dir.join(INFLIGHT_MARKER)).unwrap_or_default();
    let on_branch = crate::repos_base::run_git(prefix, &["symbolic-ref", "-q", "HEAD"])
        .is_some_and(|output| output.status.success());
    on_branch && recorded.split_whitespace().next() != Some(repo_head(prefix).as_str())
}

/// End dot's own interrupted rebase when that discards nothing of the user's: no
/// edit, and no commit.
fn heal(dir: &Path, prefix: &[OsString]) -> StrandedHead {
    // A latched signal would fail the supervised spawn; leave the
    // state (and its record) for the next run.
    if crate::cleanup::received_signal().is_some() {
        return StrandedHead::Unhealed;
    }
    if branch_moved_on(dir, prefix) {
        // Only Git's notes about the rebase go. The pull then finds the commit
        // and any edit as in every other checkout.
        let _ = crate::repos_base::run_git(prefix, &["rebase", "--quit"]);
    } else if checkout_clean(prefix) || holds_only_arriving_files(dir, prefix) {
        abort_rebase(prefix);
    }
    if rebase_state_exists(dir) {
        return StrandedHead::Unhealed;
    }
    let _ = std::fs::remove_file(dir.join(INFLIGHT_MARKER));
    StrandedHead::Healed
}

/// What a checkout without a branch to pull is in the middle of, as
/// [`stranded_head`] would classify it, read-only: no healing, no marker
/// cleanup, no git process (doctor runs it on every report).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Interruption {
    /// dot's own rebase, interrupted before it could finish or abort.
    /// Update aborts it when that discards nothing and fails otherwise.
    DotRebase,
    /// A merge, rebase, cherry-pick, revert, or `git am` dot did not
    /// start. Update warns and skips the checkout.
    UserSession,
}

/// Read-only twin of [`stranded_head`]'s classification for the
/// per-worktree git dir `git_dir`; `None` when nothing is in progress
/// (a plain detached HEAD, if HEAD has no branch).
pub(crate) fn interruption(git_dir: &Path) -> Option<Interruption> {
    if interrupted_by_dot(git_dir) {
        Some(Interruption::DotRebase)
    } else if session_exists(git_dir) {
        Some(Interruption::UserSession)
    } else {
        None
    }
}

/// Whether dot was ended while its rebase still wrote files. HEAD is on its branch
/// then, which has its upstream, so only the record tells. Every pull asks, and a
/// healthy one pays one look for a file: no Git process.
pub(crate) fn ended_while_writing(prefix: &[OsString]) -> bool {
    let has_record = |dir: &Path| dir.join(INFLIGHT_MARKER).symlink_metadata().is_ok();
    match plain_git_dir(prefix) {
        Some(dir) => has_record(&dir) && interrupted_by_dot(&dir),
        None => absolute_git_dir(prefix).is_some_and(|dir| interrupted_by_dot(&dir)),
    }
}

/// Undo what an update left that [`ended_while_writing`] found, if that is all
/// there is; the pull then starts again. Returns whether it did.
pub(crate) fn heal_ended_write(prefix: &[OsString]) -> bool {
    absolute_git_dir(prefix).is_some_and(|dir| heal(&dir, prefix) == StrandedHead::Healed)
}

/// The Git directory that `prefix` names, or that is in the work tree it names,
/// found without Git. `None` for a linked work tree and anything unusual.
fn plain_git_dir(prefix: &[OsString]) -> Option<PathBuf> {
    let named = prefix
        .iter()
        .find_map(|word| word.as_bytes().strip_prefix(b"--git-dir="));
    let dir = match (named, prefix) {
        (Some(dir), _) => PathBuf::from(std::ffi::OsStr::from_bytes(dir)),
        (None, [flag, path]) if flag == "-C" => Path::new(path).join(".git"),
        _ => return None,
    };
    dir.symlink_metadata()
        .is_ok_and(|meta| meta.is_dir())
        .then_some(dir)
}

/// Classify a checkout whose `@{u}` probe failed, or that
/// [`ended_while_writing`] found, aborting dot's own
/// interrupted rebase on the way when that discards nothing. Only
/// runs on that already-unusual path, so healthy pulls pay no extra
/// subprocess. Git failures fall back to `None` (the historical
/// silent skip).
pub(crate) fn stranded_head(prefix: &[OsString]) -> Option<Stranded> {
    let git_dir = absolute_git_dir(prefix);
    let found = git_dir.as_deref().map(|dir| (dir, interruption(dir)));
    let kind = match found {
        Some((dir, Some(Interruption::DotRebase))) => heal(dir, prefix),
        other => {
            // Whatever is in progress is not dot's: an in-flight
            // record here is stale and must never claim a later one.
            if let Some((dir, _)) = other {
                let _ = std::fs::remove_file(dir.join(INFLIGHT_MARKER));
            }
            if matches!(other, Some((_, Some(Interruption::UserSession)))) {
                StrandedHead::UserSession
            } else {
                // `symbolic-ref -q` exits 1 exactly for a detached
                // HEAD; any other failure is not evidence either way.
                let (status, head) = git_answer(prefix, &["symbolic-ref", "-q", "HEAD"])?;
                match status {
                    1 => StrandedHead::Detached,
                    0 => {
                        let lost = lost_upstream(prefix, &head)?;
                        return Some(Stranded::without_upstream(lost, git_dir));
                    }
                    _ => return None,
                }
            }
        }
    };
    Some(Stranded::new(kind, git_dir, prefix))
}

/// Exit status and trimmed stdout of one Git query, or `None` when it did not
/// run to its end.
fn git_answer(prefix: &[OsString], args: &[&str]) -> Option<(i32, String)> {
    let output = crate::repos_base::run_git(prefix, args)?;
    let text = String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string();
    Some((output.status.code()?, text))
}

/// The configured upstream (`branch.<name>.merge`) of the branch `head`.
fn upstream_setting(prefix: &[OsString], head: &str) -> Option<String> {
    let branch = head.strip_prefix("refs/heads/")?;
    match git_answer(
        prefix,
        &["config", "--get", &format!("branch.{branch}.merge")],
    )? {
        (0, merge) if !merge.is_empty() => Some(merge),
        _ => None,
    }
}

/// How a skipped pull and its record name [`StrandedHead::LostUpstream`].
pub(crate) const LOST_UPSTREAM: &str = "upstream cannot be read";

/// An upstream that is configured but that Git cannot read.
pub(crate) struct LostUpstream {
    pub(crate) problem: String,
    /// What to do about it, with commands for this checkout.
    pub(crate) step: String,
}

/// What keeps Git from reading the upstream of the branch `head`, whose `@{u}`
/// has no answer. `None` when none is configured, which is a choice; before the
/// first commit, when there is nothing to update; and when a signal ended the
/// queries, which then say nothing.
pub(crate) fn lost_upstream(prefix: &[OsString], head: &str) -> Option<LostUpstream> {
    let merge = upstream_setting(prefix, head)?;
    if repo_head(prefix).is_empty() {
        return None;
    }
    let answer = |args: &[&str]| match git_answer(prefix, args) {
        Some((0, text)) if !text.is_empty() => Some(text),
        _ => None,
    };
    let elsewhere = git_hint(prefix, "branch --set-upstream-to=REMOTE/BRANCH");
    let branch = head.strip_prefix("refs/heads/").unwrap_or(head);
    // Git names the local copy that the settings lead to, also when it is gone.
    let copy = answer(&["for-each-ref", "--format=%(upstream:short)", head]);
    let remote = answer(&["config", "--get", &format!("branch.{branch}.remote")]);
    let setting = |key: &str| {
        let remote = remote.as_deref()?;
        answer(&["config", "--get", &format!("remote.{remote}.{key}")])
    };
    let lost = match (copy, &remote, merge.strip_prefix("refs/heads/")) {
        (Some(copy), _, _) => LostUpstream {
            problem: format!("its upstream {copy} is gone here"),
            step: format!(
                "run {}; if the remote has no such branch, push it with 'dot push' or follow another: {elsewhere}",
                git_hint(prefix, "fetch")
            ),
        },
        // A bare clone, which a client can be, fetches into no local copies.
        (None, Some(remote), Some(followed))
            if setting("url").is_some() && setting("fetch").is_none() =>
        {
            let quote = |word: &str| crate::repos_pull_support::shell_quote(word.as_bytes());
            let add = format!(
                "remote set-branches --add {} {}",
                quote(remote),
                quote(followed)
            );
            LostUpstream {
                problem: format!("its remote {remote} is not set up to fetch {followed}"),
                step: format!(
                    "run {}, then {}",
                    git_hint(prefix, &add),
                    git_hint(prefix, "fetch")
                ),
            }
        }
        _ => LostUpstream {
            problem: "Git cannot follow its upstream setting".to_string(),
            step: format!("set another: {elsewhere}"),
        },
    };
    crate::cancellation::check().is_ok().then_some(lost)
}

/// Warning tail for a pull skipped by [`RebaseGuard::repeats_failure`].
pub(crate) fn repeated_failure(prefix: &[OsString]) -> String {
    format!(
        "failed to rebase onto its upstream on an earlier run and the rebase was aborted; it retries once either side moves, or rebase it yourself with {}",
        git_hint(prefix, "pull --rebase")
    )
}

/// Unmerged index entries: conflict markers in live files, from a pull
/// of the user or of an older Dot, which stashed edits. A pull on top of
/// them would fail at best and read the markers as `current` at worst,
/// so it fails instead.
pub(crate) struct Unmerged {
    /// Unmerged paths, relative to the work tree.
    paths: Vec<String>,
    /// Per-worktree git dir for the cron throttle.
    git_dir: Option<PathBuf>,
    /// State identity for the once-per-state cron warning.
    key: String,
}

impl Unmerged {
    fn new(paths: Vec<String>, prefix: &[OsString]) -> Self {
        let key = format!(
            "Unmerged {} {}\n",
            crate::repos_pull_queries::repo_head(prefix),
            paths.join("\0")
        );
        Self {
            paths,
            git_dir: absolute_git_dir(prefix),
            key,
        }
    }

    /// Warning tail listing the files and where the edit went.
    pub(crate) fn describe(&self, prefix: &[OsString]) -> String {
        let stash = git_hint(prefix, "stash list");
        let files = self.paths.join(", ");
        format!(
            "has unmerged paths with conflict markers in live files: {files}; pulls stay stopped until they are resolved (after an autostash conflict the uncommitted changes are kept in the stash, see {stash})"
        )
    }

    /// The short form of [`Self::describe`] for a record.
    pub(crate) fn reason(&self) -> String {
        format!("unmerged paths: {}", self.paths.join(", "))
    }

    /// Whether to print the warning now (once per state under cron;
    /// the status stays failed either way).
    pub(crate) fn warn_now(&self, quiet: bool) -> bool {
        throttled(self.git_dir.as_deref(), &self.key, quiet)
    }
}

/// What the index allows before any pull work starts.
pub(crate) enum IndexCheck {
    /// No unmerged entries.
    Clean,
    /// Unmerged entries inside a merge, rebase, or `git am` session
    /// the user started while HEAD kept its upstream: warn and skip
    /// like any other user session.
    Session(Stranded),
    /// Unmerged entries outside any session: fail without pulling.
    Unmerged(Unmerged),
}

/// Check the index before fetching or rebasing. One index-only git
/// call on every pull (`ls-files -u` reads no work tree); the git dir
/// is resolved only when something is unmerged.
pub(crate) fn check_index(prefix: &[OsString]) -> IndexCheck {
    let paths = unmerged_paths(prefix);
    if paths.is_empty() {
        return IndexCheck::Clean;
    }
    let git_dir = absolute_git_dir(prefix);
    if git_dir.as_deref().is_some_and(session_exists) {
        return IndexCheck::Session(Stranded::new(StrandedHead::UserSession, git_dir, prefix));
    }
    IndexCheck::Unmerged(Unmerged::new(paths, prefix))
}

/// Unmerged index paths (each once, in index order). Index-only, so
/// cheap even for the `$HOME` work tree. A failed probe reads as none
/// (the historical result).
pub(crate) fn unmerged_paths(prefix: &[OsString]) -> Vec<String> {
    let Some(output) = crate::repos_base::run_git(prefix, &["ls-files", "--unmerged", "-z"])
        .filter(|output| output.status.success())
    else {
        return Vec::new();
    };
    let mut paths: Vec<String> = Vec::new();
    // Records are `mode object stage<TAB>path`, one per stage.
    for record in output.stdout.split(|byte| *byte == 0) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let path = String::from_utf8_lossy(&record[tab + 1..]).into_owned();
        if paths.last() != Some(&path) {
            paths.push(path);
        }
    }
    paths
}

/// Marker in the per-worktree git dir recording the `HEAD upstream`
/// pair whose rebase failed and was aborted: the bare pair freezes
/// it, the pair plus [`RETRY_STRIKE`] allows one more attempt. Git
/// ignores unknown files there; nothing but [`RebaseGuard`] reads it.
const FAILED_MARKER: &str = "dot-rebase-failed";

/// Third word of a [`FAILED_MARKER`] recording a first non-conflict
/// failure.
const RETRY_STRIKE: &str = "retry";

/// The HEAD whose rebase is frozen in the per-worktree `git_dir`: the
/// [`FAILED_MARKER`] holds a bare `HEAD upstream` pair (no
/// [`RETRY_STRIKE`]), which [`RebaseGuard::repeats_failure`] refuses to
/// retry while that HEAD and upstream tip stay put. `None` without a
/// marker or for a one-strike record. One read; `dot doctor` reports it.
pub(crate) fn frozen_rebase_head(git_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(git_dir.join(FAILED_MARKER)).ok()?;
    let line = text.strip_suffix('\n')?;
    let mut words = line.split(' ');
    let (head, _upstream) = (words.next()?, words.next()?);
    words.next().is_none().then(|| head.to_string())
}

/// Marker recording the `HEAD upstream` pair of the rebase dot is
/// about to run, removed once the pull and any abort are done. A
/// rebase left in progress that matches it is dot's own, interrupted
/// by a kill or signal, and is safe for dot to abort.
const INFLIGHT_MARKER: &str = "dot-rebase-inflight";

/// Marker recording the last stranded state warned about, so cron
/// warns once per state (see [`Stranded::warn_now`]).
const WARNED_MARKER: &str = "dot-stranded-warned";

/// Rebase bookkeeping around the rebase that
/// [`pull_repo`] runs: the state observed before it (so a failure
/// only aborts a rebase this run started) and the pair it replays.
pub(crate) struct RebaseGuard {
    /// Per-worktree git dir, or `None` when unresolvable (no abort,
    /// no failure memory).
    git_dir: Option<PathBuf>,
    /// False when a merge, rebase, or `git am` was already in
    /// progress: that session belongs to the user and is never
    /// aborted or rebased over.
    armed: bool,
    /// HEAD the rebase replays (its `orig-head`).
    head: String,
    /// Resolved upstream tip it replays onto (its `onto`).
    upstream: String,
}

impl RebaseGuard {
    /// Record the pre-pull state for replaying `head` onto the
    /// resolved `upstream` tip. With no session in progress, a stale
    /// in-flight record is meaningless and is dropped.
    pub(crate) fn arm(prefix: &[OsString], head: &str, upstream: &str) -> Self {
        let git_dir = absolute_git_dir(prefix);
        let armed = git_dir.as_deref().is_some_and(|dir| !session_exists(dir));
        if armed {
            if let Some(dir) = git_dir.as_deref() {
                let _ = std::fs::remove_file(dir.join(INFLIGHT_MARKER));
                crate::repos_pull_edits::discard_leftovers(prefix, dir);
            }
        }
        Self {
            git_dir,
            armed,
            head: head.to_string(),
            upstream: upstream.to_string(),
        }
    }

    /// A merge, rebase, or `git am` session the user started while
    /// HEAD kept its upstream (a merge or am stays on the branch).
    /// Rebasing over it would fail every cycle, or silently drop an
    /// uncommitted merge, so the caller warns and skips like any
    /// other user session.
    pub(crate) fn user_session(&self, prefix: &[OsString]) -> Option<Stranded> {
        let dir = self.git_dir.as_deref().filter(|_| !self.armed)?;
        Some(Stranded::new(
            StrandedHead::UserSession,
            Some(dir.to_path_buf()),
            prefix,
        ))
    }

    /// Marker body for this attempt.
    fn pair(&self) -> String {
        format!("{} {}\n", self.head, self.upstream)
    }

    /// Whether this exact `HEAD upstream` pair is frozen: it
    /// conflicted, or failed twice, and was aborted on earlier runs.
    /// Retrying it swaps tracked files (in `$HOME`, for the base)
    /// under a running session and then hard-resets them on abort, so
    /// a save landing in that window would be lost, and a failing
    /// environment (a conflict, a broken signing setup, a stale lock)
    /// would do so every cycle. The caller reports failure without
    /// touching the work tree until the user rebases, or either side
    /// moves.
    pub(crate) fn repeats_failure(&self) -> bool {
        self.git_dir.as_deref().is_some_and(|dir| {
            std::fs::read_to_string(dir.join(FAILED_MARKER)).is_ok_and(|text| text == self.pair())
        })
    }

    /// Record this attempt as in flight just before the rebase runs,
    /// so a later run can recognize and heal it if dot dies mid-way.
    /// Best effort: without the record, an interrupted rebase reads
    /// as the user's and is only warned about, never aborted. Whatever was
    /// warned about before is over, so the next warning is news again.
    pub(crate) fn begin(&self) {
        if let Some(dir) = self.git_dir.as_deref().filter(|_| self.armed) {
            let _ = std::fs::remove_file(dir.join(WARNED_MARKER));
            let _ = std::fs::write(dir.join(INFLIGHT_MARKER), self.pair());
        }
    }

    /// Drop the in-flight record once no rebase of this attempt can
    /// remain in progress.
    fn finish(&self, dir: &Path) {
        let _ = std::fs::remove_file(dir.join(INFLIGHT_MARKER));
    }

    /// After a failed pull, abort the rebase it left behind. A
    /// failed rebase otherwise strands the checkout
    /// with conflict markers or mid-rebase files live and a detached
    /// HEAD. `--abort` restores the pre-rebase HEAD. There was no edit
    /// when the rebase started, so none is lost. Every abort records
    /// the pair for [`Self::repeats_failure`], whatever stopped the
    /// rebase. Returns false only when dot's own rebase remains in
    /// progress (its in-flight record stays, so the next run retries
    /// the abort through [`stranded_head`]); an unresolvable git dir,
    /// a failure that never started a rebase, or a session that is
    /// not this attempt's returns true.
    pub(crate) fn abort_failed(&self, prefix: &[OsString]) -> bool {
        let Some(dir) = self.git_dir.as_deref().filter(|_| self.armed) else {
            return true;
        };
        if !rebase_state_exists(dir) {
            self.finish(dir);
            return true;
        }
        // A rebase the user started in the window after `arm` replays
        // a different pair: not ours to abort or to report.
        if state_replaying(dir, &self.head, &self.upstream).is_none() {
            self.finish(dir);
            return true;
        }
        // A latched signal would fail the supervised spawn anyway:
        // leave the state and its record for the next run to heal.
        if crate::cleanup::received_signal().is_some() {
            return false;
        }
        let conflicted = !unmerged_paths(prefix).is_empty();
        abort_rebase(prefix);
        if rebase_state_exists(dir) {
            return false;
        }
        // A conflict is deterministic: freeze the pair at once. Any
        // other failure (a signing setup, a lock held by a prompt's
        // `git status`) may be transient, so it earns one retry on the
        // next run and freezes only if the same pair fails again.
        // Either way a failing environment never checks out and
        // hard-resets the work tree every cycle. Best effort: without
        // the marker the next run retries.
        let strike = format!("{} {} {RETRY_STRIKE}\n", self.head, self.upstream);
        let second = std::fs::read_to_string(dir.join(FAILED_MARKER)).is_ok_and(|t| t == strike);
        let record = if conflicted || second {
            self.pair()
        } else {
            strike
        };
        let _ = std::fs::write(dir.join(FAILED_MARKER), record);
        self.finish(dir);
        true
    }

    /// After a successful pull, forget any recorded failure and the
    /// in-flight record.
    pub(crate) fn succeeded(&self) {
        if let Some(dir) = self.git_dir.as_deref() {
            let _ = std::fs::remove_file(dir.join(FAILED_MARKER));
            self.finish(dir);
        }
    }
}

/// `_pull_base` outcome status (`REPLY_STATUS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullStatus {
    /// No upstream tracks the checkout (a branch without tracking),
    /// or a warned user session or detached HEAD (dot's own rebase
    /// that cannot be aborted reads as `Failed`).
    Skipped,
    /// The checkout already matches upstream.
    Current,
    /// The pull moved the checkout.
    Changed,
    /// Anything else went wrong.
    Failed,
}

impl PullStatus {
    /// The `REPLY_STATUS` word.
    pub fn as_str(&self) -> &'static str {
        match self {
            PullStatus::Skipped => "skipped",
            PullStatus::Current => "current",
            PullStatus::Changed => "changed",
            PullStatus::Failed => "failed",
        }
    }
}

/// Outcome of [`pull_base`]: the status plus the shell exit code (0
/// except for `Failed`).
pub struct PullBaseOutcome {
    /// The `REPLY_STATUS` decision.
    pub status: PullStatus,
    /// The shell return code.
    pub rc: i32,
    /// Why a `Skipped` pull skipped (`None` otherwise).
    pub skip: Option<SkipReason>,
    /// Why a `Failed` pull failed (`None` otherwise).
    pub reason: Option<Reason>,
}

/// Why [`pull_base`] skipped, for the verbose status row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// A branch without tracking (or no base checkout).
    NoUpstream,
    /// A merge, cherry-pick, revert, rebase, or `git am` the user
    /// started is in progress.
    Session,
    /// HEAD is detached.
    Detached,
    /// The configured upstream cannot be read, so nothing arrives any more.
    LostUpstream,
    /// The update would have to touch or carry over local edits.
    LocalEdits,
}

impl SkipReason {
    /// Parenthesized detail for `dotfiles pull skipped (...)`.
    pub fn label(self) -> &'static str {
        match self {
            SkipReason::NoUpstream => "no upstream",
            SkipReason::Session => "merge, cherry-pick, revert, rebase, or git am in progress",
            SkipReason::Detached => "detached HEAD",
            SkipReason::LostUpstream => LOST_UPSTREAM,
            SkipReason::LocalEdits => crate::repos_pull_edits::LOCAL_EDITS,
        }
    }
}

impl StrandedHead {
    /// The skip reason for a non-failing stranded state that does not
    /// continue into a pull.
    fn skip_reason(self) -> SkipReason {
        match self {
            StrandedHead::UserSession => SkipReason::Session,
            StrandedHead::Detached => SkipReason::Detached,
            StrandedHead::LostUpstream => SkipReason::LostUpstream,
            StrandedHead::Healed | StrandedHead::Unhealed => SkipReason::NoUpstream,
        }
    }
}

/// Inputs for [`pull_base`]: the base checkout, the candidate
/// environment for validation, the backup context, and the pull
/// flags. Extra git pull arguments ride `extra_args`.
pub struct PullBaseInputs<'a> {
    /// Base checkout (home is its work tree).
    pub base: &'a Base,
    /// Candidate validation environment.
    pub candidate: &'a CandidateEnv,
    /// Quarantine support (`None` backs everything as user data).
    pub quarantine: Option<QuarantineInputs>,
    /// Overlay records (`OVERLAYS`) for the restore walk.
    pub overlays: &'a [String],
    /// Reserved-roots environment for destination resolution.
    pub dest: &'a DestinationInputs,
    /// Selected manifest (`$DOT_OVERLAY_MANIFEST`).
    pub manifest: &'a str,
    /// Legacy manifest (`$DOT_OVERLAY_LEGACY_MANIFEST`).
    pub legacy_manifest: &'a str,
    /// Caller uid for the private record writer.
    pub euid: u32,
    /// Sanitized Git source root for fingerprints.
    pub source_root: &'a Path,
    /// Base for the legacy-hash throwaway repository.
    pub tmp: &'a Path,
    /// Probed move tool for the restore walk.
    pub tool: &'a MoveTool,
    /// Extra git pull arguments after the upstream.
    pub extra_args: &'a [OsString],
    /// Cron mode (`$DOT_QUIET`).
    pub quiet: bool,
    /// Verbose mode (`$DOT_VERBOSE`).
    pub verbose: bool,
    /// Logger for the dim log dump and backup warnings.
    pub log: &'a Log,
    /// Live rows reach a real terminal: the fetch may prompt the user, so
    /// its stderr is a pseudo-terminal (see `prepare_base_upstream`).
    pub terminal: bool,
}

/// `_pull_base`: fetch the upstream, fast-path the current
/// generation, validate the candidate, snapshot the parents, pull
/// with backup retry, and normalize the updated modes.
pub fn pull_base(
    inputs: &PullBaseInputs<'_>,
    moves: &mut MoveCache,
    out: &mut dyn Write,
    warnings: &mut dyn Write,
) -> PullBaseOutcome {
    let failed = |reason: Reason| PullBaseOutcome {
        status: PullStatus::Failed,
        rc: 1,
        skip: None,
        reason: Some(reason),
    };
    let done = |status| PullBaseOutcome {
        status,
        rc: 0,
        skip: None,
        reason: None,
    };
    let skipped = |reason| PullBaseOutcome {
        status: PullStatus::Skipped,
        rc: 0,
        skip: Some(reason),
        reason: None,
    };
    // A missing topology has no git function to probe, like the
    // shell's failing `_base_git`.
    let Some(prefix) = inputs.base.git_prefix() else {
        return skipped(SkipReason::NoUpstream);
    };
    if !has_upstream(&prefix) || ended_while_writing(&prefix) {
        let Some(stranded) = stranded_head(&prefix) else {
            return skipped(SkipReason::NoUpstream);
        };
        if stranded.warn_now(inputs.quiet) {
            inputs.log.warn(
                warnings,
                &format!(
                    "  warning: dotfiles checkout {}",
                    stranded.describe(&prefix)
                ),
            );
        }
        if stranded.fails() {
            return failed(Reason::new(UNABORTED));
        }
        // A healed checkout is back on its branch: pull it now rather
        // than waiting a cycle. Anything else keeps the skip.
        if stranded.kind != StrandedHead::Healed || !has_upstream(&prefix) {
            return skipped(stranded.kind.skip_reason());
        }
    }
    // Before any fetch or rebase: conflict markers in live files must
    // never read as `current`, and nothing may rebase over them.
    match check_index(&prefix) {
        IndexCheck::Clean => {}
        IndexCheck::Session(session) => {
            if session.warn_now(inputs.quiet) {
                inputs.log.warn(
                    warnings,
                    &format!("  warning: dotfiles checkout {}", session.describe(&prefix)),
                );
            }
            return skipped(SkipReason::Session);
        }
        IndexCheck::Unmerged(unmerged) => {
            if unmerged.warn_now(inputs.quiet) {
                inputs.log.warn(
                    warnings,
                    &format!(
                        "  warning: dotfiles checkout {}",
                        unmerged.describe(&prefix)
                    ),
                );
            }
            return failed(Reason::new(unmerged.reason()));
        }
    }
    // With the Repos row hidden (quiet, cron), name the repository above its
    // fetch output, as an overlay's is named.
    let mut header = Vec::new();
    if inputs.quiet {
        inputs.log.warn(&mut header, "  dotfiles fetch output:");
    }
    let mut fetch_output = crate::repos_pull_support::HeaderFirst::new(warnings, header);
    let mut kept = Kept::new(&mut fetch_output);
    let fetched = prepare_base_upstream(inputs.base, &mut kept, inputs.terminal);
    let upstream = match fetched {
        Ok(upstream) => upstream,
        Err(1) => return failed(Reason::new(NO_UPSTREAM)),
        Err(_) => return failed(Reason::from_git(&kept.text(), NO_FETCH)),
    };
    settle_interrupted(&prefix, &upstream);
    let (accept_status, head_before) = accept_current_generation(
        &prefix,
        "base",
        &upstream,
        inputs.candidate,
        inputs.log,
        warnings,
    );
    match accept_status {
        0 => return done(PullStatus::Current),
        1 => {}
        _ => return failed(Reason::new(LOCAL_GENERATION)),
    }
    if !validate_candidate_tree(
        &prefix,
        "base",
        &upstream,
        inputs.candidate,
        inputs.log,
        warnings,
    ) {
        return failed(Reason::new(CANDIDATE));
    }
    if let Some(problem) = candidate_config_problem(&prefix, &upstream, inputs.candidate, warnings)
    {
        inputs.log.warn(
            warnings,
            &format!(
                "  warning: dotfiles stay as they are, because the new config would stop every dot command: {problem}"
            ),
        );
        return failed(Reason::new(problem));
    }
    // The snapshot is in-memory `identity\trelative` text, not a temp
    // file: nothing to release, and it must never reach a path API
    // (long snapshots exceed NAME_MAX and failed a successful pull).
    let Some(snapshot) =
        snapshot_updated_path_parents(&prefix, &inputs.base.home, &head_before, &upstream)
    else {
        return failed(Reason::new(FOLDERS));
    };
    if !repo_head_is(&prefix, &head_before) {
        return failed(Reason::new(MOVED));
    }
    // The prefix carries only the topology flags; `_base_git`
    // supplies the `git` binary itself.
    let edits = LocalEdits::find(&prefix, &upstream, inputs.extra_args);
    let command = edits.pull_command(&prefix, &upstream, inputs.extra_args);
    let repo_inputs = PullRepoInputs {
        home: &inputs.base.home,
        root: &inputs.base.home,
        base: inputs.base,
        quarantine: inputs.quarantine.clone(),
        overlays: inputs.overlays,
        dest: inputs.dest,
        manifest: inputs.manifest,
        legacy_manifest: inputs.legacy_manifest,
        euid: inputs.euid,
        source_root: inputs.source_root,
        tmp: inputs.tmp,
        tool: inputs.tool,
        command: &command,
        quiet: inputs.quiet,
        verbose: inputs.verbose,
        log: inputs.log,
    };
    let rebase = RebaseGuard::arm(&prefix, &head_before, &upstream);
    if let Some(session) = rebase.user_session(&prefix) {
        if session.warn_now(inputs.quiet) {
            inputs.log.warn(
                warnings,
                &format!("  warning: dotfiles checkout {}", session.describe(&prefix)),
            );
        }
        return skipped(SkipReason::Session);
    }
    if rebase.repeats_failure() {
        inputs.log.warn(
            warnings,
            &format!("  warning: dotfiles checkout {}", repeated_failure(&prefix)),
        );
        return failed(Reason::new(REPEATED));
    }
    if edits.block() {
        if edits.warn_now(inputs.quiet) {
            inputs.log.warn(
                warnings,
                &format!("  warning: dotfiles checkout {}", edits.describe(&prefix)),
            );
        }
        return skipped(SkipReason::LocalEdits);
    }
    edits.prepare(&prefix, &upstream);
    let _links = SuspendedLinks::suspend(inputs, &prefix, edits.target(&upstream));
    rebase.begin();
    if let Err(reason) = pull_repo(&repo_inputs, moves, out, warnings) {
        if !rebase.abort_failed(&prefix) {
            inputs.log.warn(
                warnings,
                &format!("  warning: dotfiles checkout {}", unaborted(&prefix)),
            );
        }
        return failed(reason);
    }
    rebase.succeeded();
    edits.settle(&prefix);
    let head_after = repo_head(&prefix);
    let mut status = PullStatus::Current;
    if !head_before.is_empty() && !head_after.is_empty() && head_before != head_after {
        let normalized = read_umask()
            .map(crate::startup::ensure_umask_ceiling)
            .is_ok_and(|mask| {
                normalize_updated_paths(
                    &prefix,
                    &inputs.base.home,
                    "base",
                    &head_before,
                    &head_after,
                    &snapshot,
                    &inputs.base.home,
                    inputs.overlays,
                    mask,
                )
            });
        if !normalized {
            return failed(Reason::new(NOT_NORMALIZED));
        }
        status = PullStatus::Changed;
    }
    done(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_runners_pin_the_c_locale_and_pass_argv_verbatim() {
        // The conflict-backup detector and the quiet-output filter match
        // literal English git messages, so both runners pin `LC_ALL=C`
        // whatever locale the caller has.
        let scope = dot_test_support::TempDir::new("pull-runner-locale").expect("fixture");
        let record = scope.path().join("record");
        let argv = |status: &str| -> Vec<OsString> {
            vec![
                OsString::from("/bin/sh"),
                OsString::from("-c"),
                OsString::from(format!(
                    "printf '%s|%s\\n' \"$LC_ALL\" \"$*\" >\"$0\"; printf 'logged\\n'; exit {status}"
                )),
                record.clone().into_os_string(),
                OsString::from("pull"),
                OsString::from("--quiet"),
            ]
        };
        let log = scope.path().join("pull.log");
        assert_eq!(run_pull_to_log(&log, &argv("3")), 3);
        assert_eq!(std::fs::read(&record).unwrap(), b"C|pull --quiet\n");
        assert_eq!(std::fs::read(&log).unwrap(), b"logged\n");
        std::fs::remove_file(&record).unwrap();
        assert_eq!(run_streaming(&argv("0")), 0);
        assert_eq!(std::fs::read(&record).unwrap(), b"C|pull --quiet\n");
        assert_eq!(run_streaming(&[]), 127);
    }

    #[test]
    fn logfile_create_allocates_unique_empty_private_files() {
        use std::os::unix::fs::PermissionsExt as _;
        let first = logfile_create().unwrap();
        let second = logfile_create().unwrap();
        assert_ne!(first, second);
        for path in [first, second] {
            let meta = std::fs::metadata(&path).unwrap();
            assert_eq!(meta.len(), 0);
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn rebase_state_ignores_an_am_session() {
        // `git am` shares `rebase-apply` but marks it `applying`; that
        // session is the user's and must neither read as a stranded
        // rebase nor arm an abort.
        let scope = dot_test_support::TempDir::new("rebase-state").unwrap();
        let dir = scope.path();
        assert!(!rebase_state_exists(dir));
        std::fs::create_dir(dir.join("rebase-apply")).unwrap();
        assert!(rebase_state_exists(dir));
        std::fs::write(dir.join("rebase-apply/applying"), b"").unwrap();
        assert!(!rebase_state_exists(dir));
        std::fs::remove_dir_all(dir.join("rebase-apply")).unwrap();
        std::fs::create_dir(dir.join("rebase-merge")).unwrap();
        assert!(rebase_state_exists(dir));
    }

    #[test]
    fn abort_only_claims_a_rebase_of_this_attempts_pair() {
        // A rebase the user started between arming and the pull
        // replays a different pair and must not be aborted as ours.
        let scope = dot_test_support::TempDir::new("rebase-owner").unwrap();
        let dir = scope.path();
        let (head, upstream) = ("a".repeat(40), "b".repeat(40));
        let guard = RebaseGuard {
            git_dir: Some(dir.to_path_buf()),
            armed: true,
            head: head.clone(),
            upstream: upstream.clone(),
        };
        let state = dir.join("rebase-merge");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join("orig-head"), format!("{head}\n")).unwrap();
        std::fs::write(state.join("onto"), format!("{}\n", "c".repeat(40))).unwrap();
        assert!(state_replaying(dir, &head, &upstream).is_none());
        std::fs::write(state.join("onto"), format!("{upstream}\n")).unwrap();
        assert!(state_replaying(dir, &head, &upstream).is_some());
        // Not ours means no abort and no failure record; the session
        // stays for the user.
        std::fs::write(state.join("orig-head"), "user\n").unwrap();
        assert!(guard.abort_failed(&[]));
        assert!(state.exists());
        assert!(!dir.join(FAILED_MARKER).exists());
    }

    #[test]
    fn only_the_recorded_pair_reads_as_dots_interrupted_rebase() {
        let scope = dot_test_support::TempDir::new("rebase-inflight").unwrap();
        let dir = scope.path();
        let state = dir.join("rebase-merge");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join("orig-head"), "h\n").unwrap();
        std::fs::write(state.join("onto"), "u\n").unwrap();
        // No record: the user's.
        assert!(!interrupted_by_dot(dir));
        std::fs::write(dir.join(INFLIGHT_MARKER), "h other\n").unwrap();
        assert!(!interrupted_by_dot(dir));
        // A torn or malformed record never claims a session.
        std::fs::write(dir.join(INFLIGHT_MARKER), "h").unwrap();
        assert!(!interrupted_by_dot(dir));
        std::fs::write(dir.join(INFLIGHT_MARKER), "h u\n").unwrap();
        assert!(interrupted_by_dot(dir));
        // A record written long before this rebase started is stale
        // (dot died outside the rebase, or it was aborted by hand): a
        // later rebase over the same pair is the user's.
        let marker = std::fs::File::options()
            .write(true)
            .open(dir.join(INFLIGHT_MARKER))
            .unwrap();
        let old = std::time::SystemTime::now() - INFLIGHT_WINDOW * 2;
        marker.set_modified(old).unwrap();
        assert!(!interrupted_by_dot(dir));
        marker
            .set_modified(std::time::SystemTime::now() + INFLIGHT_WINDOW)
            .unwrap();
        assert!(!interrupted_by_dot(dir));
        marker.set_modified(std::time::SystemTime::now()).unwrap();
        assert!(interrupted_by_dot(dir));
        // `git am` shares `rebase-apply`; it is never dot's.
        std::fs::remove_dir_all(&state).unwrap();
        let apply = dir.join("rebase-apply");
        std::fs::create_dir(&apply).unwrap();
        std::fs::write(apply.join("orig-head"), "h\n").unwrap();
        std::fs::write(apply.join("onto"), "u\n").unwrap();
        std::fs::write(apply.join("applying"), b"").unwrap();
        assert!(!interrupted_by_dot(dir));
    }

    #[test]
    fn hints_quote_the_checkout_prefix() {
        let prefix = [
            OsString::from("--git-dir=/h/a b/.dotfiles"),
            OsString::from("--work-tree=/h/a b"),
        ];
        assert_eq!(
            git_hint(&prefix, "rebase --abort"),
            "'git --git-dir=/h/a\\ b/.dotfiles --work-tree=/h/a\\ b rebase --abort'"
        );
    }
}
