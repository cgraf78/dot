//! Pull support primitives from `lib/dot/repos/pull.sh`.
//!
//! The conflict-log parser, the timestamped backup directory maker,
//! the worker-fleet accounting, and the upstream preparation. The conflict-backup orchestrator lives
//! in [`crate::repos_pull_backup`].

use crate::cleanup::Limit;
use crate::stillness::Stillness;

/// `_pull_conflicts_from_log`: list the untracked files a failed pull
/// names after its "untracked working tree files would be overwritten
/// by" marker, one per line.
///
/// Preserves the established line-filter contract: lines before the
/// marker are ignored; a line of leading whitespace followed by a
/// non-space character emits with the whitespace run stripped; the
/// first other line after the marker ends the listing (like awk's
/// `exit`). The marker line itself never emits.
pub fn conflicts_from_log(log: &str) -> Vec<String> {
    const MARKER: &str = "untracked working tree files would be overwritten by";
    let mut files = Vec::new();
    let mut in_conflicts = false;
    for line in log.split('\n') {
        if !in_conflicts {
            if line.contains(MARKER) {
                in_conflicts = true;
            }
            continue;
        }
        // POSIX `[:space:]` exactly (space, \t, \n, \v, \f, \r):
        // Unicode whitespace must not strip, like the shell.
        let stripped = line.trim_start_matches([' ', '\t', '\n', '\x0B', '\x0C', '\r']);
        if !stripped.is_empty() && stripped.len() != line.len() {
            files.push(stripped.to_string());
        } else {
            break;
        }
    }
    files
}

/// Current local `%Y%m%d%H%M%S` stamp without launching a helper.
fn date_stamp() -> Option<String> {
    crate::temp::local_timestamp()
}

/// Why [`backup_dir`] produced no directory.
///
/// The caller fails closed without printing this, like the shell's silent
/// `REPLY=""`; the reason exists so a failure can be diagnosed instead of
/// collapsing every cause into one absent value.
#[derive(Debug)]
pub enum BackupDirError {
    /// A handled signal latched before a creation step.
    Interrupted,
    /// The leaf attempt at `path` failed with `error` and ended the search:
    /// the first non-collision sibling error, or the last collision once
    /// every randomized sibling was taken. A non-collision error on the
    /// stamped name does not end the search, so it is reported only when
    /// no sibling attempt ran. `NotFound` with `root_created == false`
    /// means the root step failed first, so the forwarded `mkdir`
    /// diagnostics name that failure.
    Leaf {
        /// Directory whose creation failed last.
        path: std::path::PathBuf,
        /// Error from that creation.
        error: std::io::Error,
        /// Whether the earlier root `mkdir -p` step reported success. A
        /// `NotFound` leaf after a successful root step points at a root
        /// removed in between rather than at the root step itself.
        root_created: bool,
    },
}

/// `_backup_dir`: create `$HOME/.dot-backup/pull/<stamp>` and report
/// it (`Ok`), falling back to an exclusive randomized sibling when the stamped name
/// collides and to an error when nothing is creatable — the shell's
/// `REPLY=""` plus exit 1. A failed `date` degrades exactly like the
/// shell's empty command substitution (the join keeps the root, whose
/// `mkdir` then succeeds on the existing directory).
///
/// The shell's first `mkdir -p` is unguarded, so its diagnostics leak
/// to stderr while creation continues below; the owned helper forwards those
/// bytes to `warnings`. The stamped and randomized leaf attempts stay
/// suppressed on both sides; their failure travels only in the returned
/// [`BackupDirError`].
pub fn backup_dir(
    home: &str,
    warnings: &mut dyn std::io::Write,
) -> Result<std::path::PathBuf, BackupDirError> {
    use std::os::unix::fs::DirBuilderExt;
    use std::path::Path;
    let interrupted = |_| BackupDirError::Interrupted;
    crate::cancellation::check().map_err(interrupted)?;
    let root = Path::new(home).join(".dot-backup/pull");
    // Unguarded like the shell: diagnostics leak while creation
    // continues below.
    let root_created = crate::temp::mkdir_forwarded(&root, warnings);
    let stamp = date_stamp().unwrap_or_default();
    let backup = root.join(stamp);
    crate::cancellation::check().map_err(interrupted)?;
    let mut failure = match std::fs::DirBuilder::new().mode(0o700).create(&backup) {
        Ok(()) => return Ok(backup),
        Err(error) => BackupDirError::Leaf {
            path: backup.clone(),
            error,
            root_created,
        },
    };
    let Some(leaf) = backup.file_name() else {
        return Err(failure);
    };
    let leaf = leaf.to_string_lossy();
    for _ in 0..crate::temp::TMP_RETRIES {
        crate::cancellation::check().map_err(interrupted)?;
        let candidate = root.join(format!("{leaf}.{}", crate::temp::random_suffix()));
        match std::fs::DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                failure = BackupDirError::Leaf {
                    path: candidate,
                    error,
                    root_created,
                };
            }
            Err(error) => {
                return Err(BackupDirError::Leaf {
                    path: candidate,
                    error,
                    root_created,
                });
            }
        }
    }
    Err(failure)
}

/// `_pull_overlay_result_prefix`: `<dir>/<idx>` with the worker
/// index zero-padded to three, exactly like `printf %s/%03d`.
/// `idx` is always a worker counter in practice.
pub fn result_prefix(dir: &str, idx: i64) -> String {
    format!("{dir}/{idx:03}")
}

/// Worker-fleet tally behind `_pull_overlay_record_status`:
/// per-status counters plus the changed-items accumulator the
/// deferred stage finish reports through.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PullTally {
    /// `DOT_PULL_OVERLAY_FAILED`.
    pub failed: u64,
    /// `DOT_PULL_OVERLAY_CHANGED`.
    pub changed: u64,
    /// `DOT_PULL_OVERLAY_SKIPPED`.
    pub skipped: u64,
    /// `DOT_PULL_OVERLAY_CURRENT`.
    pub current: u64,
    /// `DOT_PULL_OVERLAY_CHANGED_ITEMS`, newline-terminated lines.
    pub changed_items: String,
}

/// `_pull_overlay_record_status`: bump the tally for `status` and
/// return the `"<name> <status>"` summary line, or `None` for an
/// empty status (the shell returns before appending). Unknown
/// statuses still summarize but tally nothing, like the shell's
/// `case` fall-through.
pub fn record_status(name: &str, status: &str, tally: &mut PullTally) -> Option<String> {
    if status.is_empty() {
        return None;
    }
    match status {
        "failed" => tally.failed += 1,
        "changed" => {
            tally.changed += 1;
            tally.changed_items.push_str(name);
            tally.changed_items.push_str(" dotfiles updated\n");
        }
        "cloned" => {
            tally.changed += 1;
            tally.changed_items.push_str(name);
            tally.changed_items.push_str(" dotfiles cloned\n");
        }
        "skipped" | "lost-upstream" | "local-edits" | "stuck" => tally.skipped += 1,
        "current" => tally.current += 1,
        _ => {}
    }
    Some(format!("{name} {status}"))
}

/// `_pull_overlay_active`: a live worktree, or any entry with a
/// configured URL. The shell also receives the overlay name and the
/// optional flag, but neither decides.
pub fn overlay_active(path: &std::path::Path, url: &str) -> bool {
    crate::overlays::is_worktree(path) || !url.is_empty()
}

/// Resolve `@{u}` to its remote name, or `None` when there is no
/// usable `remote/branch` shape (missing slash, empty remote).
pub(crate) fn upstream_remote(upstream: &str) -> Option<&str> {
    let (remote, branch) = upstream.split_once('/')?;
    if remote.is_empty() || branch.is_empty() {
        return None;
    }
    Some(remote)
}

/// Trimmed `@{u}` tracking name under `prefix`, shared with the
/// upstream gate and dirty checks through the memoized raw probe.
/// Trims and rejects empty exactly like the direct `rev_parse`
/// probe it replaces.
fn upstream_name(prefix: &[std::ffi::OsString]) -> Option<String> {
    let raw = crate::overlays::cached_upstream_raw(prefix)?;
    let text = raw.trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(text)
}

/// Run `git rev-parse` under `prefix`, returning trimmed stdout on
/// success (empty on any failure, like `$(... || true)` downstream
/// of an `|| return`).
fn rev_parse(prefix: &[std::ffi::OsString], args: &[&str]) -> Option<String> {
    let mut full = vec!["rev-parse"];
    full.extend_from_slice(args);
    let output = crate::repos_base::run_git(prefix, &full)?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(text)
}

/// A writer that puts `header` in front of the first bytes written to
/// `inner`, and nothing when nothing is written.
pub(crate) struct HeaderFirst<'a> {
    inner: &'a mut dyn std::io::Write,
    header: Vec<u8>,
}

impl<'a> HeaderFirst<'a> {
    /// Write `header` ahead of whatever reaches `inner` first.
    pub(crate) fn new(inner: &'a mut dyn std::io::Write, header: Vec<u8>) -> Self {
        HeaderFirst { inner, header }
    }
}

impl std::io::Write for HeaderFirst<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if !bytes.is_empty() && !self.header.is_empty() {
            let header = std::mem::take(&mut self.header);
            self.inner.write_all(&header)?;
        }
        self.inner.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// How long a transfer of an update may stand still. A remote that stops
/// answering in the middle can keep Git waiting for ever, and the update lock
/// with it, so every later update of the host would find it taken. One that
/// gets on may take as long as it needs, and `dot fetch` has no limit.
pub(crate) const FETCH_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);

/// [`FETCH_LIMIT`], or what a test has set for its thread.
pub(crate) fn transfer_patience() -> std::time::Duration {
    #[cfg(test)]
    if let Some(patience) = tests::PATIENCE.get() {
        return patience;
    }
    FETCH_LIMIT
}

/// How a fetch ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchEnd {
    Done,
    Failed,
    /// Stopped, because it stood still.
    TimedOut,
}

/// The line that says why a fetch was stopped.
pub(crate) fn fetch_timeout_notice(limit: std::time::Duration) -> String {
    format!(
        "fetch stopped: nothing arrived for {} ('dot fetch' has no limit)",
        patience_text(limit)
    )
}

/// The line that says why a first clone was stopped.
pub(crate) fn clone_timeout_notice(limit: std::time::Duration) -> String {
    timeout_notice("clone", limit)
}

/// The line that says why the Git command `name` was stopped.
pub(crate) fn timeout_notice(name: &str, limit: std::time::Duration) -> String {
    format!(
        "{name} stopped: nothing arrived for {}",
        patience_text(limit)
    )
}

fn patience_text(limit: std::time::Duration) -> String {
    match limit.as_secs() {
        seconds if seconds >= 60 && seconds % 60 == 0 => format!("{} minutes", seconds / 60),
        seconds => format!("{seconds} seconds"),
    }
}

/// Fetch `remote` under `prefix` unless it stands still for `limit`, without any
/// output.
pub(crate) fn fetch_quietly(
    prefix: &[std::ffi::OsString],
    remote: &str,
    limit: std::time::Duration,
) -> FetchEnd {
    fetch_in_session(prefix, remote, &mut std::io::sink(), limit)
}

/// Fetch in a session of its own, where a stalled transport can be stopped
/// with Git, but nothing can ask the user. Git's diagnostics go to `sink`.
fn fetch_in_session(
    prefix: &[std::ffi::OsString],
    remote: &str,
    sink: &mut dyn std::io::Write,
    limit: std::time::Duration,
) -> FetchEnd {
    let mut cmd = crate::init_client_identity::host_git_command();
    cmd.args(prefix)
        .args(fetch_args(remote))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    fetch_end(crate::cleanup::run_session_forward_stderr(
        cmd,
        sink,
        Limit::Still(Stillness::new(limit, false)),
    ))
}

fn fetch_end(status: i32) -> FetchEnd {
    match status {
        0 => FetchEnd::Done,
        crate::cleanup::TIMED_OUT_STATUS => FetchEnd::TimedOut,
        _ => FetchEnd::Failed,
    }
}

fn fetch_args(remote: &str) -> [&str; 4] {
    ["fetch", "--quiet", "--no-write-fetch-head", remote]
}

/// Run `git fetch` under `prefix` in the foreground, its diagnostics
/// indented under the stage on `warnings` instead of the inherited
/// descriptor: written straight to the terminal they landed at the end
/// of the live Repos row. Stdin and stdout stay inherited and the child
/// keeps Dot's controlling terminal, so prompts that open `/dev/tty`
/// (credentials, SSH passphrases and host keys) still reach the user.
/// With `terminal`, stderr is a private pseudo-terminal rather than a
/// pipe, so a child that prints a notice only when stderr is a terminal
/// (an SSH security-key touch request) still prints it, through
/// `warnings`. A failed diagnostic write never fails the fetch;
/// `warnings` already remembers undelivered output for the exit status.
/// A fetch that stood still for `limit` is stopped and says so there too, but
/// not while it asks the user. Without a controlling
/// terminal nobody can be asked, so the fetch runs in its own session, which
/// can be stopped as a whole.
fn fetch(
    prefix: &[std::ffi::OsString],
    remote: &str,
    warnings: &mut dyn std::io::Write,
    terminal: bool,
    limit: std::time::Duration,
) -> FetchEnd {
    /// Forwards to `inner`, reporting success either way.
    struct Lenient<'a, 'b>(&'a mut crate::progress_ui::IndentedLines<'b>);
    impl std::io::Write for Lenient<'_, '_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.write_all(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            let _ = self.0.flush();
            Ok(())
        }
    }
    let mut indented = crate::progress_ui::IndentedLines::new(warnings);
    let mut sink = Lenient(&mut indented);
    let end = if crate::cleanup::has_controlling_terminal() {
        fetch_in_foreground(prefix, remote, &mut sink, terminal, limit)
    } else {
        fetch_in_session(prefix, remote, &mut sink, limit)
    };
    if end == FetchEnd::TimedOut {
        let _ = indented.write_line(&fetch_timeout_notice(limit));
    }
    end
}

/// Fetch beside Dot, where the user can answer prompts.
fn fetch_in_foreground(
    prefix: &[std::ffi::OsString],
    remote: &str,
    sink: &mut dyn std::io::Write,
    terminal: bool,
    limit: std::time::Duration,
) -> FetchEnd {
    let mut cmd = crate::init_client_identity::host_git_command();
    cmd.args(prefix)
        .args(fetch_args(remote))
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit());
    let still = Limit::Still(Stillness::new(limit, true));
    // The pseudo-terminal's bytes reach stderr: only when stderr is the
    // terminal too, or terminal formatting would land in a log file.
    fetch_end(
        if terminal && std::io::IsTerminal::is_terminal(&std::io::stderr()) {
            crate::cleanup::run_foreground_forward_stderr_terminal(cmd, sink, still)
        } else {
            crate::cleanup::run_foreground_forward_stderr(cmd, sink, still)
        },
    )
}

/// `_repo_prepare_base_upstream`: fetch the base checkout's upstream
/// remote and resolve the fetched tip. Returns the commit id, or the
/// shell's numeric failure: 1 for no usable upstream, 2 for a failed
/// fetch, 3 for an unresolvable tip. Fetch diagnostics go to `warnings`;
/// `terminal` says live rows reach a real terminal (see `fetch`).
pub fn prepare_base_upstream(
    base: &crate::repos_base::Base,
    warnings: &mut dyn std::io::Write,
    terminal: bool,
) -> Result<String, u8> {
    prepare_base_upstream_within(base, warnings, terminal, transfer_patience())
}

fn prepare_base_upstream_within(
    base: &crate::repos_base::Base,
    warnings: &mut dyn std::io::Write,
    terminal: bool,
    limit: std::time::Duration,
) -> Result<String, u8> {
    let prefix = base.git_prefix().ok_or(1u8)?;
    let upstream = upstream_name(&prefix).ok_or(1u8)?;
    let remote = upstream_remote(&upstream).ok_or(1u8)?;
    if fetch(&prefix, remote, warnings, terminal, limit) != FetchEnd::Done {
        return Err(2);
    }
    let tip = format!("{upstream}^{{commit}}");
    let tip = rev_parse(&prefix, &["--verify", tip.as_str()]).ok_or(3u8)?;
    bring_missing_files(&prefix, &tip, warnings, limit)?;
    Ok(tip)
}

/// `_repo_prepare_overlay_upstream`: fetch one overlay's upstream
/// remote and resolve the fetched tip. Same shape as
/// [`prepare_base_upstream`], except an unresolvable tip is also a 2
/// and fetch diagnostics go to `unsaid`, for the record alone, when there is one
/// (otherwise to `warnings`). That one was stopped at its limit is said either
/// way: it kept every other repository waiting. The fetch is skipped when `prefetch` holds a
/// probe proving it would change nothing.
pub fn prepare_overlay_upstream(
    path: &std::path::Path,
    unsaid: Option<&mut Vec<u8>>,
    prefetch: Option<&crate::repos_prefetch::Prefetch>,
    warnings: &mut dyn std::io::Write,
) -> Result<String, u8> {
    prepare_overlay_upstream_within(path, unsaid, prefetch, warnings, transfer_patience())
}

fn prepare_overlay_upstream_within(
    path: &std::path::Path,
    unsaid: Option<&mut Vec<u8>>,
    prefetch: Option<&crate::repos_prefetch::Prefetch>,
    warnings: &mut dyn std::io::Write,
    limit: std::time::Duration,
) -> Result<String, u8> {
    let prefix = vec![std::ffi::OsString::from("-C"), path.as_os_str().to_owned()];
    let upstream = upstream_name(&prefix).ok_or(1u8)?;
    let remote = upstream_remote(&upstream).ok_or(1u8)?;
    // A probe started alongside the base fetch may already prove this fetch
    // would change nothing; see `crate::repos_prefetch`.
    let fetched = if prefetch.is_some_and(|probes| probes.take_proof(path, &upstream)) {
        true
    } else if let Some(unsaid) = unsaid {
        let end = fetch_in_session(&prefix, remote, unsaid, limit);
        if end == FetchEnd::TimedOut {
            let _ = crate::progress_ui::IndentedLines::new(warnings)
                .write_line(&fetch_timeout_notice(limit));
        }
        end == FetchEnd::Done
    } else {
        // Overlay fetches run in parallel workers whose output is replayed
        // later, so a pseudo-terminal would only delay what it shows.
        fetch(&prefix, remote, warnings, false, limit) == FetchEnd::Done
    };
    if !fetched {
        return Err(2);
    }
    let tip = format!("{upstream}^{{commit}}");
    let tip = rev_parse(&prefix, &["--verify", tip.as_str()]).ok_or(2u8)?;
    bring_missing_files(&prefix, &tip, warnings, limit)?;
    Ok(tip)
}

/// Complete the fetch of a partial clone: bring the files that an update to
/// `tip` needs. Returns 2, like a stopped fetch, when that stands still for
/// `limit`.
fn bring_missing_files(
    prefix: &[std::ffi::OsString],
    tip: &str,
    warnings: &mut dyn std::io::Write,
    limit: std::time::Duration,
) -> Result<(), u8> {
    if missing_files_arrive(prefix, tip, limit) {
        return Ok(());
    }
    let _ =
        crate::progress_ui::IndentedLines::new(warnings).write_line(&fetch_timeout_notice(limit));
    Err(2)
}

/// Let a partial clone fetch the files that an update to `tip` reads, and say
/// whether that came to an end: false when nothing arrived for `limit`. Always
/// true for another repository, which has them.
///
/// Such a clone fetches a file only when something reads it. Later steps would
/// do so in the middle of their work, where they must not be stopped: a merge
/// has by then deleted the files that the update removes. This only reads, so
/// it can be stopped at any time. Any other failure is left to those steps.
/// So is everything in a sparse checkout, where this would also bring the files
/// that are not checked out.
pub(crate) fn missing_files_arrive(
    prefix: &[std::ffi::OsString],
    tip: &str,
    limit: std::time::Duration,
) -> bool {
    let sparse = || {
        crate::repos_base::run_git(prefix, &["config", "--bool", "core.sparseCheckout"])
            .is_some_and(|output| output.stdout.trim_ascii() == b"true")
    };
    if !is_partial_clone(prefix) || sparse() {
        return true;
    }
    let both = format!("HEAD...{tip}");
    let local = format!("{tip}...HEAD");
    // Git fetches what a comparison needs in one go. This one also names the
    // files of the common ancestor, which a rebase of local commits reads.
    let files = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--shortstat",
        &both,
    ];
    // Such a rebase also compares each local commit with each new one, and so
    // reads versions in between. Without local commits this reads nothing.
    let versions = [
        "rev-list",
        "--count",
        "--cherry-pick",
        "--right-only",
        &local,
    ];
    [files, versions].iter().all(|args| {
        let mut cmd = crate::init_client_identity::host_git_command();
        cmd.args(prefix)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        let end = fetch_end(crate::cleanup::run_session_forward_stderr(
            cmd,
            &mut std::io::sink(),
            Limit::Still(Stillness::new(limit, false)),
        ));
        end != FetchEnd::TimedOut
    })
}

/// Whether the repository under `prefix` fetches files only when they are read.
///
/// Every update asks, and hardly any repository is one, so this reads the
/// settings that Git writes for it instead of starting Git.
pub(crate) fn is_partial_clone(prefix: &[std::ffi::OsString]) -> bool {
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

    let git_dir = prefix.iter().find_map(|word| {
        let dir = word.as_bytes().strip_prefix(b"--git-dir=")?;
        Some(std::path::PathBuf::from(std::ffi::OsString::from_vec(
            dir.to_vec(),
        )))
    });
    let work_tree = || {
        let at = prefix.iter().position(|word| word == "-C")?;
        Some(std::path::Path::new(prefix.get(at + 1)?).join(".git"))
    };
    let Some(git_dir) = git_dir.or_else(work_tree) else {
        return false;
    };
    if !git_dir.is_dir() {
        // A linked work tree keeps them elsewhere.
        let settings = r"^(extensions\.partialclone|remote\..*\.promisor)$";
        return crate::repos_base::run_git(prefix, &["config", "--get-regexp", settings])
            .is_some_and(|output| output.status.success());
    }
    std::fs::read_to_string(git_dir.join("config")).is_ok_and(|settings| {
        settings.lines().any(|line| {
            let line = line.trim_start().to_ascii_lowercase();
            line.starts_with("promisor") || line.starts_with("partialclone")
        })
    })
}

/// A shell command as a next step spells it: in single quotes (`run 'dot
/// update'`), the style dotfiles' doctor extensions use, so the command's
/// end is clear inside prose. Callers [`shell_quote`] any path inside it
/// first. A command whose own quoting holds a `'` is left bare, since
/// nesting it would break copying the command.
pub fn quote_command(command: &str) -> String {
    if command.contains('\'') {
        command.to_string()
    } else {
        format!("'{command}'")
    }
}

/// One word of `printf %q` quoting, mirroring C-locale bash on raw
/// bytes: empty reads `''`, words of `[A-Za-z0-9_@%+=:,./-]` stay
/// literal, other printable bytes take bare backslash escapes, and
/// anything else (controls, DEL, non-ASCII) takes the `$'...'`
/// form with C mnemonics (`\a\b\E\f\n\r\t\v`) or octal escapes.
/// Non-ASCII bytes always take octal here; under a UTF-8 locale bash
/// would print them literally, but both spellings re-parse to the
/// same bytes, so the quoted command stays correct everywhere.
pub fn shell_quote(text: &[u8]) -> String {
    fn safe(byte: u8) -> bool {
        matches!(
            byte,
            b'a'..=b'z'
                | b'A'..=b'Z'
                | b'0'..=b'9'
                | b'_'
                | b'@'
                | b'%'
                | b'+'
                | b'='
                | b':'
                | b','
                | b'.'
                | b'/'
                | b'-'
        )
    }
    if text.is_empty() {
        return "''".to_string();
    }
    if text.iter().all(|byte| safe(*byte)) {
        return String::from_utf8_lossy(text).into_owned();
    }
    if text.iter().all(|byte| (0x20..0x7f).contains(byte)) {
        let mut out = String::new();
        for byte in text {
            if safe(*byte) {
                out.push(*byte as char);
            } else {
                out.push('\\');
                out.push(*byte as char);
            }
        }
        return out;
    }
    let mut out = String::from("$'");
    for byte in text {
        match byte {
            0x07 => out.push_str("\\a"),
            0x08 => out.push_str("\\b"),
            0x09 => out.push_str("\\t"),
            0x0a => out.push_str("\\n"),
            0x0b => out.push_str("\\v"),
            0x0c => out.push_str("\\f"),
            0x0d => out.push_str("\\r"),
            0x1b => out.push_str("\\E"),
            b'\'' => out.push_str("\\'"),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(*byte as char),
            _ => out.push_str(&format!("\\{byte:03o}")),
        }
    }
    out.push('\'');
    out
}

/// The adoption command for an origin mismatch: `remote add` for a
/// missing origin, `config --replace-all` for multiple URLs, else
/// `remote set-url`. Paths and URLs go through [`shell_quote`].
pub fn adopt_command(path: &str, expected: &str, actual: &str) -> String {
    let path = shell_quote(path.as_bytes());
    let expected = shell_quote(expected.as_bytes());
    match actual {
        "<missing>" => format!("git -C {path} remote add origin {expected}"),
        "<multiple origin URLs>" => {
            format!("git -C {path} config --replace-all remote.origin.url {expected}")
        }
        _ => format!("git -C {path} remote set-url origin {expected}"),
    }
}

/// Inputs for [`origin_mismatch`]: the overlay identity, the
/// observed state, and the raw UI flags.
pub struct OriginMismatch<'a> {
    /// Overlay name for messages.
    pub name: &'a str,
    /// Checkout path, quoted into the adopt command.
    pub path: &'a str,
    /// Configured URL, quoted into the adopt command.
    pub expected: &'a str,
    /// Observed state: `<missing>`, `<multiple origin URLs>`, or a URL.
    pub actual: &'a str,
    /// `DOT_UI_TOTAL`: counted UI takes status rows when `> 0`.
    pub ui_total: Option<&'a str>,
    /// `DOT_QUIET`: status rows stay silent at arithmetic 1, like
    /// `_ui_status`; warnings always print.
    pub quiet: Option<&'a str>,
}

/// `_overlay_origin_mismatch`: explain the mismatch and show the
/// adoption command, as warning status rows under counted UI or as
/// stderr warnings otherwise. Returns `(stdout, stderr,
/// live_active)`; the flag always drains because both rows clear
/// through it in turn.
pub fn origin_mismatch(
    palette: &crate::progress_ui::Palette,
    live_active: bool,
    multibyte: bool,
    details: &OriginMismatch<'_>,
) -> (Vec<u8>, Vec<u8>, bool) {
    let adopt = adopt_command(details.path, details.expected, details.actual);
    let quiet = crate::progress_ui::arith_value(details.quiet.unwrap_or("0")) == Some(1);
    if details
        .ui_total
        .and_then(crate::progress_ui::arith_value)
        .is_some_and(|total| total > 0)
    {
        let first = format!(
            "{} overlay origin mismatch: expected {}, found {}",
            details.name, details.expected, details.actual
        );
        let second = format!("verify the checkout, then adopt it with: {adopt}");
        let (mut out, live) = crate::progress_ui::status(
            palette,
            quiet,
            live_active,
            b"warning",
            first.as_bytes(),
            multibyte,
        );
        let (rest, live) = crate::progress_ui::status(
            palette,
            quiet,
            live,
            b"warning",
            second.as_bytes(),
            multibyte,
        );
        out.extend_from_slice(&rest);
        return (out, Vec::new(), live);
    }
    let mut err = Vec::new();
    for line in [
        format!(
            "  warning: {} overlay origin does not match its configured URL",
            details.name
        ),
        format!("    expected: {}", details.expected),
        format!("    found:    {}", details.actual),
        format!("    verify the checkout, then adopt it with: {adopt}"),
    ] {
        err.extend_from_slice(palette.yellow.as_bytes());
        err.extend_from_slice(line.as_bytes());
        err.extend_from_slice(palette.reset.as_bytes());
        err.push(b'\n');
    }
    (Vec::new(), err, live_active)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::time::{Duration, Instant};

    pub(crate) const LIMIT: Duration = Duration::from_secs(2);

    thread_local! {
        pub(super) static PATIENCE: std::cell::Cell<Option<Duration>> =
            const { std::cell::Cell::new(None) };
    }

    /// Run `work` with [`LIMIT`] in place of [`FETCH_LIMIT`] on this thread.
    pub(crate) fn with_short_patience<T>(work: impl FnOnce() -> T) -> T {
        PATIENCE.set(Some(LIMIT));
        let result = work();
        PATIENCE.set(None);
        result
    }

    /// A checkout whose remote accepts the connection and then says nothing.
    pub(crate) struct StalledRemote {
        root: dot_test_support::TempDir,
        pub(crate) work: std::path::PathBuf,
    }

    impl StalledRemote {
        pub(crate) fn new(label: &str) -> Self {
            Self::with_transport(label, "exec sleep 300")
        }

        /// `wait` is the shell code of the stand-in for `ssh`.
        fn with_transport(label: &str, wait: &str) -> Self {
            let root = dot_test_support::TempDir::new(label).expect("fixture");
            let work = root.path().join("work");
            let script = root.path().join("ssh");
            let pid = root.path().join("pid");
            std::fs::write(
                &script,
                format!(
                    "echo $$ >'{}.new' && mv '{0}.new' '{0}'\necho one >>'{0}s'\n{wait}\n",
                    pid.display()
                ),
            )
            .expect("stand-in for ssh");
            std::fs::create_dir(&work).expect("work tree");
            std::fs::write(work.join("tracked"), "one\n").expect("tracked file");
            let ssh = format!("core.sshCommand=/bin/sh '{}'", script.display());
            let git = |args: &[&str]| {
                let status = dot_test_support::git()
                    .arg("-C")
                    .arg(&work)
                    .args(args)
                    .status()
                    .expect("git");
                assert!(status.success(), "git {args:?}");
            };
            git(&["init", "--quiet", "-b", "main"]);
            git(&["add", "tracked"]);
            git(&[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "one",
            ]);
            let (key, value) = ssh.split_once('=').expect("a setting");
            git(&["config", key, value]);
            // Else Git first runs it with `-G` and without its stderr.
            git(&["config", "ssh.variant", "ssh"]);
            git(&["remote", "add", "origin", "ssh://example.invalid/repo"]);
            git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
            git(&["config", "branch.main.remote", "origin"]);
            git(&["config", "branch.main.merge", "refs/heads/main"]);
            StalledRemote { root, work }
        }

        pub(crate) fn prefix(&self) -> Vec<OsString> {
            vec!["-C".into(), self.work.clone().into()]
        }

        /// A stand-in for Git that reaches this remote without a repository.
        pub(crate) fn git_with_its_transport(&self) -> std::path::PathBuf {
            let program = self.root.path().join("git");
            let script = format!(
                "#!/bin/sh\nexec '{}' -c ssh.variant=ssh -c core.sshCommand=\"/bin/sh '{}'\" \"$@\"\n",
                dot_test_support::real_tool("git").display(),
                self.root.path().join("ssh").display()
            );
            dot_test_support::publish_fixture_script(&program, &script).expect("git");
            program
        }

        /// How often something has connected to it.
        pub(crate) fn connections(&self) -> usize {
            std::fs::read_to_string(self.root.path().join("pids"))
                .map_or(0, |log| log.lines().count())
        }

        /// The connection must not outlive the fetch that was stopped.
        pub(crate) fn assert_transport_ended(&self) {
            self.assert_ended("pid");
        }

        fn assert_ended(&self, record: &str) {
            let pid = std::fs::read_to_string(self.root.path().join(record))
                .expect("the fetch reached its remote");
            let deadline = Instant::now() + Duration::from_secs(10);
            // One that has ended can wait to be collected (`Z`).
            let state = || {
                let output = std::process::Command::new("ps")
                    .args(["-o", "stat=", "-p", pid.trim()])
                    .output()
                    .expect("ps");
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            };
            while !(state().is_empty() || state().starts_with('Z')) {
                assert!(
                    Instant::now() < deadline,
                    "process {} still runs: {}",
                    pid.trim(),
                    state()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    const NOTICE: &str =
        "    fetch stopped: nothing arrived for 2 seconds ('dot fetch' has no limit)\n";

    #[test]
    fn a_stalled_base_fetch_ends_and_says_so() {
        let stalled = StalledRemote::new("stalled-base");
        let base = crate::repos_base::Base {
            topology: crate::repos_base::Topology::Ordinary,
            client_git_dir: String::new(),
            home: stalled.work.to_string_lossy().into_owned(),
        };
        let mut warnings = Vec::new();
        let started = Instant::now();
        assert_eq!(
            prepare_base_upstream_within(&base, &mut warnings, false, LIMIT),
            Err(2)
        );
        assert!(started.elapsed() >= LIMIT);
        assert_eq!(String::from_utf8(warnings).expect("UTF-8"), NOTICE);
        stalled.assert_transport_ended();
    }

    #[test]
    fn a_stalled_overlay_fetch_ends_and_says_so_even_when_it_is_optional() {
        for (label, optional) in [("stalled-overlay", false), ("stalled-optional", true)] {
            let stalled = StalledRemote::new(label);
            let mut warnings = Vec::new();
            assert_eq!(
                prepare_overlay_upstream_within(
                    &stalled.work,
                    optional.then_some(&mut Vec::new()),
                    None,
                    &mut warnings,
                    LIMIT
                ),
                Err(2),
                "{label}"
            );
            assert_eq!(
                String::from_utf8(warnings).expect("UTF-8"),
                NOTICE,
                "{label}"
            );
            stalled.assert_transport_ended();
        }
    }

    #[test]
    fn a_stalled_transport_that_ignores_term_does_not_hold_the_fetch() {
        let stubborn = "trap '' TERM HUP; while :; do sleep 0.1; done";
        let stalled = StalledRemote::with_transport("stalled-stubborn", stubborn);
        assert_eq!(
            fetch_quietly(&stalled.prefix(), "origin", LIMIT),
            FetchEnd::TimedOut
        );
        stalled.assert_transport_ended();
    }

    #[test]
    fn a_fetch_beside_the_users_terminal_ends_with_its_transport() {
        // Git and its helpers run in Dot's own process group there.
        let nested = "sh -c 'echo $$ >\"$0\"; sleep 300; true' \"${0%ssh}inner\"; true";
        let stalled = StalledRemote::with_transport("stalled-foreground", nested);
        assert_eq!(
            fetch_in_foreground(&stalled.prefix(), "origin", &mut Vec::new(), false, LIMIT),
            FetchEnd::TimedOut
        );
        stalled.assert_transport_ended();
        stalled.assert_ended("inner");
    }

    #[test]
    fn a_transport_that_ignores_term_beside_the_terminal_does_not_hold_the_fetch() {
        let stalled = StalledRemote::with_transport(
            "stalled-foreground-stubborn",
            "trap '' TERM; i=0; while [ $i -lt 120 ]; do sleep 0.1; i=$((i+1)); done",
        );
        let started = Instant::now();
        assert_eq!(
            fetch_in_foreground(&stalled.prefix(), "origin", &mut Vec::new(), false, LIMIT),
            FetchEnd::TimedOut
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_question_on_the_terminal_keeps_a_fetch() {
        use std::os::fd::{FromRawFd as _, OwnedFd};
        use std::os::unix::process::CommandExt as _;

        const MARK: &str = "DOT_TEST_QUESTION_ON_A_TERMINAL";
        if std::env::var_os(MARK).is_none() {
            // Again, alone, in a session of its own with a terminal.
            let (master, slave) = crate::cleanup::terminal_pair().expect("a terminal");
            // SAFETY: both were just opened and belong to nobody else.
            let (_master, slave) =
                unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
            let test = "repos_pull_support::tests::a_question_on_the_terminal_keeps_a_fetch";
            let mut command = std::process::Command::new(std::env::current_exe().expect("itself"));
            command
                .args(["--exact", test, "--nocapture", "--test-threads=1"])
                .env(MARK, "1")
                .stdin(slave);
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let output = command.output().expect("the test again");
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let asking = "exec 9</dev/tty\nsleep 5\nexec 9<&-\nexit 7";
        let asked = StalledRemote::with_transport("asking-foreground", asking);
        let started = Instant::now();
        assert_eq!(
            fetch_in_foreground(&asked.prefix(), "origin", &mut Vec::new(), false, LIMIT),
            FetchEnd::Failed,
            "ended after {:?} during a question",
            started.elapsed()
        );
        assert!(started.elapsed() >= Duration::from_secs(5));
    }

    #[test]
    fn what_the_remote_said_stays_before_the_notice() {
        let stalled = StalledRemote::with_transport(
            "stalled-banner",
            "printf 'a banner' >&2; exec sleep 300",
        );
        let mut warnings = Vec::new();
        assert_eq!(
            fetch(&stalled.prefix(), "origin", &mut warnings, false, LIMIT),
            FetchEnd::TimedOut
        );
        assert_eq!(
            String::from_utf8(warnings).expect("UTF-8"),
            format!("    a banner\n{NOTICE}")
        );
    }

    /// Shell code for the stand-in for `ssh`: it runs what Git asks for, and
    /// hands on `bytes` of the answer at a time, with a pause after each.
    fn slow_transport(bytes: u32) -> String {
        format!(
            "for command; do :; done\n\
             sh -c \"$command\" | while count=$(dd bs={bytes} count=1 2>/dev/null | tee /dev/fd/3 | wc -c)\n\
             [ \"$count\" -gt 0 ]; do sleep 0.2; done 3>&1"
        )
    }

    /// Text that does not get smaller when Git packs it.
    fn noise(bytes: usize) -> String {
        let mut state = 1u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            char::from(b' ' + (state >> 24) as u8 % 90)
        };
        (0..bytes).map(|_| next()).collect()
    }

    fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
        let output = dot_test_support::git()
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .expect("git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn a_slow_fetch_takes_longer_than_the_limit_and_finishes() {
        let slow = StalledRemote::with_transport("slow-fetch", &slow_transport(60_000));
        let source = slow.root.path().join("source");
        git_in(slow.root.path(), &["clone", "--quiet", "work", "source"]);
        // One file in a small fetch: Git shows nothing of it on the disk before
        // it is complete, and not every system tells of a smaller one.
        std::fs::write(source.join("tracked"), noise(800_000)).expect("a large file");
        git_in(&source, &["commit", "--quiet", "-am", "large"]);
        let url = format!("ssh://example.invalid{}", source.display());
        git_in(&slow.work, &["remote", "set-url", "origin", &url]);
        let started = Instant::now();
        let end = fetch_quietly(&slow.prefix(), "origin", LIMIT);
        assert_eq!(end, FetchEnd::Done);
        assert!(started.elapsed() > LIMIT, "too fast to prove anything");
        assert_eq!(
            git_in(&slow.work, &["rev-parse", "origin/main"]),
            git_in(&source, &["rev-parse", "main"])
        );
    }

    /// A partial clone with a fetched update whose files are still missing.
    /// From here on its remote is silent.
    pub(crate) fn partial_clone(label: &str) -> (StalledRemote, std::path::PathBuf, String) {
        let stalled = StalledRemote::new(label);
        let source = &stalled.work;
        for setting in ["uploadpack.allowFilter", "uploadpack.allowAnySHA1InWant"] {
            git_in(source, &["config", setting, "true"]);
        }
        let url = format!("file://{}", source.display());
        let args = ["clone", "--quiet", "--filter=blob:none", &url, "partial"];
        git_in(stalled.root.path(), &args);
        let partial = stalled.root.path().join("partial");
        std::fs::write(source.join("tracked"), "two\n").expect("a change");
        git_in(source, &["commit", "--quiet", "-am", "two"]);
        git_in(&partial, &["fetch", "--quiet"]);
        let silent = git_in(source, &["config", "core.sshCommand"]);
        git_in(&partial, &["config", "core.sshCommand", &silent]);
        git_in(&partial, &["config", "ssh.variant", "ssh"]);
        let tip = git_in(&partial, &["rev-parse", "origin/main"]);
        (stalled, partial, tip)
    }

    fn missing_files(partial: &std::path::Path) -> usize {
        let args = ["rev-list", "--objects", "--missing=print", "origin/main"];
        git_in(partial, &args)
            .lines()
            .filter(|line| line.starts_with('?'))
            .count()
    }

    #[test]
    fn the_missing_files_of_a_partial_clone_come_with_the_fetch() {
        let (_stalled, partial, tip) = partial_clone("partial-complete");
        let prefix = ["-C".into(), partial.clone().into_os_string()];
        assert_eq!(missing_files(&partial), 1);
        let mut warnings = Vec::new();
        let end = bring_missing_files(&prefix, &tip, &mut warnings, LIMIT);
        assert_eq!(end, Ok(()));
        assert_eq!(missing_files(&partial), 0);
        assert!(warnings.is_empty());
    }

    #[test]
    fn a_partial_clone_with_local_commits_gets_the_versions_in_between() {
        let (stalled, partial, _) = partial_clone("partial-local");
        std::fs::write(partial.join("tracked"), "mine\n").expect("a local change");
        git_in(&partial, &["commit", "--quiet", "-am", "mine"]);
        for version in ["three\n", "four\n"] {
            std::fs::write(stalled.work.join("tracked"), version).expect("a change");
            git_in(&stalled.work, &["commit", "--quiet", "-am", "more"]);
        }
        git_in(&partial, &["fetch", "--quiet"]);
        let tip = git_in(&partial, &["rev-parse", "origin/main"]);
        let prefix = ["-C".into(), partial.clone().into_os_string()];
        assert_eq!(missing_files(&partial), 3);
        assert!(missing_files_arrive(&prefix, &tip, LIMIT));
        assert_eq!(missing_files(&partial), 0);
    }

    #[test]
    fn a_remote_that_keeps_back_missing_files_stops_the_update_before_it_begins() {
        let (stalled, partial, tip) = partial_clone("partial-stalled");
        let url = "ssh://example.invalid/repo";
        git_in(&partial, &["remote", "set-url", "origin", url]);
        let prefix = ["-C".into(), partial.clone().into_os_string()];
        let mut warnings = Vec::new();
        let end = bring_missing_files(&prefix, &tip, &mut warnings, LIMIT);
        assert_eq!(end, Err(2));
        assert_eq!(String::from_utf8(warnings).expect("UTF-8"), NOTICE);
        stalled.assert_transport_ended();
        assert_eq!(git_in(&partial, &["status", "--porcelain"]), "");
    }

    #[test]
    fn stopped_updates_are_no_failed_rebases_and_the_next_one_goes_through() {
        let (_stalled, partial, _) = partial_clone("partial-again");
        std::fs::write(partial.join("mine"), "mine\n").expect("a local file");
        git_in(&partial, &["add", "mine"]);
        git_in(&partial, &["commit", "--quiet", "-m", "mine"]);
        let url = git_in(&partial, &["remote", "get-url", "origin"]);
        let prepare =
            || prepare_overlay_upstream_within(&partial, None, None, &mut Vec::new(), LIMIT);
        let silent = "ssh://example.invalid/repo";
        git_in(&partial, &["remote", "set-url", "origin", silent]);
        for _ in 0..2 {
            assert_eq!(prepare(), Err(2));
        }
        // After two failed rebases dot would no longer try.
        assert!(!partial.join(".git/dot-rebase-failed").exists());
        git_in(&partial, &["remote", "set-url", "origin", &url]);
        let tip = prepare().expect("the line is back");
        git_in(&partial, &["remote", "set-url", "origin", silent]);
        git_in(&partial, &["rebase", "--quiet", &tip]);
        assert_eq!(git_in(&partial, &["status", "--porcelain"]), "");
    }

    /// Let the remote of a partial clone answer the next connection, which is
    /// the fetch, and no other.
    pub(crate) fn answer_once(stalled: &StalledRemote, partial: &std::path::Path) {
        let root = stalled.root.path().display();
        let once = stalled.root.path().join("once");
        std::fs::write(
            &once,
            format!(
                "[ -e '{root}/asked' ] && exec /bin/sh '{root}/ssh' \"$@\"\n\
                 : >'{root}/asked'\n\
                 for command; do :; done\n\
                 exec sh -c \"$command\"\n"
            ),
        )
        .expect("stand-in for ssh");
        let ssh = format!("/bin/sh '{}'", once.display());
        git_in(partial, &["config", "core.sshCommand", &ssh]);
        let url = format!("ssh://example.invalid{}", stalled.work.display());
        git_in(partial, &["remote", "set-url", "origin", &url]);
    }

    #[test]
    fn base_and_overlay_wait_for_missing_files_only_so_long() {
        let base = |partial: &std::path::Path, warnings: &mut Vec<u8>| {
            let base = crate::repos_base::Base {
                topology: crate::repos_base::Topology::Ordinary,
                client_git_dir: String::new(),
                home: partial.to_string_lossy().into_owned(),
            };
            prepare_base_upstream(&base, warnings, false)
        };
        let overlay = |partial: &std::path::Path, warnings: &mut Vec<u8>| {
            prepare_overlay_upstream(partial, Some(&mut Vec::new()), None, warnings)
        };
        type Prepare<'a> = &'a dyn Fn(&std::path::Path, &mut Vec<u8>) -> Result<String, u8>;
        for (label, prepare) in [
            ("partial-base", &base as Prepare<'_>),
            ("partial-overlay", &overlay as Prepare<'_>),
        ] {
            let (stalled, partial, tip) = partial_clone(label);
            answer_once(&stalled, &partial);
            let mut warnings = Vec::new();
            let end = with_short_patience(|| prepare(&partial, &mut warnings));
            assert_eq!(end, Err(2), "{label}");
            assert_eq!(String::from_utf8(warnings).expect("UTF-8"), NOTICE);
            assert_eq!(stalled.connections(), 1, "{label}");

            let url = format!("file://{}", stalled.work.display());
            git_in(&partial, &["remote", "set-url", "origin", &url]);
            assert_eq!(prepare(&partial, &mut Vec::new()), Ok(tip), "{label}");
            assert_eq!(missing_files(&partial), 0, "{label}");
        }
    }

    #[test]
    fn a_sparse_checkout_does_not_get_files_that_it_leaves_out() {
        let (_stalled, partial, tip) = partial_clone("partial-sparse");
        let sparse = ["sparse-checkout", "set", "--no-cone", "/other"];
        git_in(&partial, &sparse);
        let prefix = ["-C".into(), partial.clone().into_os_string()];
        assert!(missing_files_arrive(&prefix, &tip, LIMIT));
        assert_eq!(missing_files(&partial), 1);
    }

    #[test]
    fn only_a_partial_clone_counts_as_one() {
        let (stalled, partial, _) = partial_clone("partial-known");
        git_in(&partial, &["worktree", "add", "--quiet", "../linked"]);
        let is_partial = |dir: &std::path::Path| {
            is_partial_clone(&["-C".into(), dir.to_path_buf().into_os_string()])
        };
        assert!(is_partial(&partial));
        assert!(is_partial(&stalled.root.path().join("linked")));
        assert!(!is_partial(&stalled.work));
        let git_dir = format!("--git-dir={}", partial.join(".git").display());
        assert!(is_partial_clone(&[git_dir.into(), "--work-tree=/".into()]));
    }

    #[test]
    fn the_limit_reads_in_minutes() {
        assert!(fetch_timeout_notice(FETCH_LIMIT).contains("for 10 minutes ("));
        assert!(fetch_timeout_notice(Duration::from_secs(90)).contains("for 90 seconds ("));
    }
}
