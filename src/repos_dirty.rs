//! Dirty-worktree detection and normalization from
//! `lib/dot/repos/dirty.sh` for `dot update --cron`.
//!
//! Every function takes the git command prefix explicitly (a base
//! [`crate::repos_base::Base`] prefix or `["-C", path]` for an
//! overlay), mirroring the shell's `"$@"` prefix passing. Overlay
//! records parse through
//! [`crate::repos_base::overlay_path_sync`]; worktree checks reuse
//! [`crate::overlays::is_worktree`].
//!
//! Engine boundaries: [`crate::repos_base::run_git`] nulls stdin
//! and stderr and pipes stdout, matching the shell's `2>/dev/null`
//! inspection calls. `_normalize_filtered` evaluates sequentially:
//! the shell fans out across a cleanup-registry process group when
//! several repos qualify, but the probes are silent and every
//! failure is ignored, so the fan-out is unobservable (no output,
//! always success).

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;

use crate::overlays::is_worktree;
use crate::repos_base::{RepoKind, literal_path, overlay_path_sync, run_git};
use crate::repos_pull_support::{
    FetchEnd, fetch_quietly, fetch_timeout_notice, is_partial_clone, missing_files_arrive,
    transfer_patience,
};

/// Arguments of a diff that fails if a file differs, whatever the user has
/// configured: an external tool would decide by its own status, and without the
/// refresh a file that only has a new time counts as changed.
const DIFF_CONTENT: [&str; 5] = [
    "-c",
    "diff.autoRefreshIndex=true",
    "diff",
    "--quiet",
    "--no-ext-diff",
];

/// A quiet boolean git probe: success decides, output ignored.
fn git_quiet_ok(prefix: &[OsString], args: &[&str]) -> bool {
    run_git(prefix, args).is_some_and(|output| output.status.success())
}

/// `$(prefix args)` as lines: trailing newlines stripped like
/// command substitution, empty output reads zero lines (the
/// `mapfile`-empty precedent), other lines kept verbatim.
fn git_lines(prefix: &[OsString], args: &[&str]) -> Vec<String> {
    let output = match run_git(prefix, args) {
        Some(output) if output.status.success() => output,
        _ => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let trimmed = text.trim_end_matches('\n');
    if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('\n').map(str::to_string).collect()
    }
}

/// Whether tracked files differ from HEAD in content or mode.
///
/// `diff-index` also reports a file that only has a new time. Git clears that
/// up when it refreshes its index, so look again after that. A clean tree needs
/// no refresh. One that fails, on a locked index for example, leaves the tree
/// dirty.
fn is_dirty(prefix: &[OsString]) -> bool {
    let is_clean = || git_quiet_ok(prefix, &["diff-index", "--quiet", "HEAD"]);
    if is_clean() {
        return false;
    }
    let _ = run_git(prefix, &["update-index", "-q", "--refresh"]);
    !is_clean()
}

/// `_is_worktree_dirty`: uncommitted changes in the base repository
/// or in any git-synchronized overlay worktree.
pub fn is_worktree_dirty(base: Option<&[OsString]>, overlays: &[String]) -> bool {
    if let Some(prefix) = base {
        if is_dirty(prefix) {
            return true;
        }
    }
    for entry in overlays {
        let (path, sync) = overlay_path_sync(entry);
        if sync != "git" {
            continue;
        }
        if !is_worktree(Path::new(&path)) {
            continue;
        }
        let prefix = [OsString::from("-C"), OsString::from(&path)];
        if is_dirty(&prefix) {
            return true;
        }
    }
    false
}

/// Dirty display lines across the base repository and
/// git-synchronized overlay worktrees (`diff-index --name-only
/// HEAD`): base files bare, overlay files prefixed with their
/// worktree path. Failed listings read empty, so unresolvable
/// repositories contribute nothing. Feeds the cron `skip` outcome
/// detail (capped at the writer).
pub fn dirty_file_list(base: Option<&[OsString]>, overlays: &[String]) -> Vec<String> {
    let mut files = Vec::new();
    if let Some(prefix) = base {
        files.extend(
            git_lines(prefix, &["diff-index", "--name-only", "HEAD"])
                .into_iter()
                .filter(|file| !file.is_empty()),
        );
    }
    for entry in overlays {
        let (path, sync) = overlay_path_sync(entry);
        if sync != "git" {
            continue;
        }
        if !is_worktree(Path::new(&path)) {
            continue;
        }
        let prefix = [OsString::from("-C"), OsString::from(&path)];
        for file in git_lines(&prefix, &["diff-index", "--name-only", "HEAD"]) {
            if file.is_empty() {
                continue;
            }
            files.push(format!("{path}/{file}"));
        }
    }
    files
}

/// `_checkout_dirty_files`: revert exactly the currently-dirty
/// tracked files, one at a time, ignoring per-file errors. A failed
/// listing reads empty, so nothing happens. Cancellation breaks the
/// loop (a partially reverted tree still reads dirty downstream,
/// and `pull` re-verifies before proceeding, so stopping early is
/// fail-safe).
pub fn checkout_dirty_files(prefix: &[OsString]) {
    for file in git_lines(prefix, &["diff-index", "--name-only", "HEAD"]) {
        if file.is_empty() {
            continue;
        }
        if crate::cancellation::check().is_err() {
            break;
        }
        let _ = run_git(prefix, &["checkout", "--", &literal_path(&file)]);
    }
}

/// Resolve one dirty repository: fetch its upstream and check out
/// the dirty files only when every one matches the remote.
/// Returns true when the repository is clean afterwards. A fetch that was
/// stopped at `limit` is reported to `warnings`; the files are then compared
/// with the upstream as it was fetched before, except in a partial clone, which
/// stays dirty.
fn resolve_one(
    worktree: &str,
    prefix: &[OsString],
    limit: std::time::Duration,
    warnings: &mut dyn std::io::Write,
) -> bool {
    if !is_dirty(prefix) {
        return true;
    }
    // Files that an update was still writing when it was ended are no edits. Left
    // to the comparison below, a file that Git had only deleted would stop every
    // scheduled update.
    if crate::repos_pull::ended_while_writing(prefix) {
        let healed = crate::repos_pull::heal_ended_write(prefix);
        let what = if healed {
            "an update was ended while it wrote files; it starts again".to_string()
        } else {
            crate::repos_pull::unaborted(prefix)
        };
        let _ = writeln!(warnings, "  warning: {worktree}: {what}");
        if !healed {
            return false;
        }
        // An edit beside a commit made since is still there.
        if !is_dirty(prefix) {
            return true;
        }
    }
    let upstream = configured_upstream(prefix).unwrap_or_default();
    if !upstream.is_empty() {
        let remote = upstream.split('/').next().unwrap_or("");
        let stopped = fetch_quietly(prefix, remote, limit) == FetchEnd::TimedOut;
        // To compare the files, a partial clone may have to fetch some first,
        // and would wait for the same dead connection, then without a limit.
        let missing = if stopped {
            is_partial_clone(prefix)
        } else {
            !missing_files_arrive(prefix, &upstream, limit)
        };
        if stopped || missing {
            let _ = writeln!(
                warnings,
                "  warning: {worktree}: {}",
                fetch_timeout_notice(limit)
            );
        }
        if missing {
            return false;
        }
    }
    if !upstream.is_empty() && dirty_files_match_ref(worktree, &upstream, prefix) {
        checkout_dirty_files(prefix);
        true
    } else {
        false
    }
}

/// `_try_resolve_dirty`: repair dirty worktrees whose files exactly
/// match the configured upstream, across the base repository and
/// git-synchronized overlays. Real local edits keep the tree dirty.
/// Returns true when every repository is clean afterwards.
pub fn try_resolve_dirty(
    home: &str,
    base: Option<&[OsString]>,
    overlays: &[String],
    warnings: &mut dyn std::io::Write,
) -> bool {
    let mut clean = match base {
        Some(prefix) => resolve_one(home, prefix, transfer_patience(), warnings),
        None => true,
    };
    for entry in overlays {
        let (path, sync) = overlay_path_sync(entry);
        if sync != "git" {
            continue;
        }
        if !is_worktree(Path::new(&path)) {
            continue;
        }
        let prefix = [OsString::from("-C"), OsString::from(&path)];
        if !resolve_one(&path, &prefix, transfer_patience(), warnings) {
            clean = false;
        }
    }
    clean
}

/// `_repo_configured_upstream`: the `remote/branch` upstream, or
/// `None` when absent, bare, or unparsable. The remote is the part
/// before the first `/` (`${upstream%%/*}`), which must differ from
/// the whole.
pub fn configured_upstream(prefix: &[OsString]) -> Option<String> {
    let text = crate::overlays::cached_upstream_raw(prefix)?;
    let upstream = text.trim_end_matches('\n');
    let remote = upstream.split('/').next().unwrap_or("");
    if remote.is_empty() || remote == upstream {
        return None;
    }
    Some(upstream.to_string())
}

/// `_dirty_files_match_ref`: every dirty file's worktree content
/// hashes equal to its content on `remote_ref`. A failed listing or
/// an unverifiable ref refuses. Empty lines are NOT skipped, and an
/// empty listing still runs one empty iteration (`<<<` always feeds
/// a newline): hashing `"$worktree/"` fails, so clean trees refuse
/// like the shell.
///
/// The caller then restores the files from the index, so a match also says that
/// this loses nothing: see `is_restorable`.
pub fn dirty_files_match_ref(worktree: &str, remote_ref: &str, prefix: &[OsString]) -> bool {
    let files = match run_git(prefix, &["diff-index", "--name-only", "HEAD"]) {
        Some(output) if output.status.success() => output.stdout,
        _ => return false,
    };
    if !git_quiet_ok(prefix, &["rev-parse", "--verify", remote_ref]) {
        return false;
    }
    let text = String::from_utf8_lossy(&files);
    let trimmed = text.trim_end_matches('\n');
    let files: Vec<&str> = if trimmed.is_empty() {
        // One empty iteration, exactly like the shell.
        vec![""]
    } else {
        trimmed.split('\n').collect()
    };
    for file in files {
        let target = format!("{worktree}/{file}");
        let work = run_git(prefix, &["hash-object", target.as_str()]);
        let remote = run_git(
            prefix,
            &["rev-parse", format!("{remote_ref}:{file}").as_str()],
        );
        match (work, remote) {
            (Some(work), Some(remote)) if work.status.success() && remote.status.success() => {
                if work.stdout != remote.stdout || !is_restorable(prefix, remote_ref, file) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Whether the live `file` is that of `version`, also in its mode and type.
///
/// Git compares only files that are in the index, so one that was taken out of it
/// but is still there counts as different.
pub(crate) fn has_version(prefix: &[OsString], version: &str, file: &str) -> bool {
    let path = literal_path(file);
    run_git(prefix, &["ls-files", "--others", "--", &path])
        .is_some_and(|output| output.status.success() && output.stdout.is_empty())
        && git_quiet_ok(
            prefix,
            &[&DIFF_CONTENT[..], &[version, "--", &path]].concat(),
        )
}

/// Whether `file`, whose content is that of `remote_ref`, can be restored from
/// the index without losing an edit.
///
/// Its mode and type have to match as well: a file made executable, or replaced
/// by a link to the same content, is an edit. And the index has to hold the
/// version of the upstream, or the one that both sides started from. A staged
/// one, or one from a commit that was not pushed, would overwrite the file,
/// although the user has put it back since.
fn is_restorable(prefix: &[OsString], remote_ref: &str, file: &str) -> bool {
    let path = literal_path(file);
    let indexed = |version: &str| {
        let args = ["diff-index", "--cached", "--quiet", version, "--", &path];
        git_quiet_ok(prefix, &args)
    };
    has_version(prefix, remote_ref, file)
        && (indexed(remote_ref)
            || git_lines(prefix, &["merge-base", "HEAD", remote_ref])
                .first()
                .is_some_and(|base| indexed(base)))
}

/// `_dirty_files_match_remote`: the base repository's dirty files
/// against its configured upstream. No base or no upstream refuses.
pub fn dirty_files_match_remote(home: &str, base: Option<&[OsString]>) -> bool {
    let prefix = match base {
        Some(prefix) => prefix,
        None => return false,
    };
    let upstream = match configured_upstream(prefix) {
        Some(upstream) => upstream,
        None => return false,
    };
    dirty_files_match_ref(home, &upstream, prefix)
}

/// `_normalize_dirty_files`: re-checkout the stat-dirty-but-content-
/// clean (mtime-only) files. Files with real content differences are
/// left alone; listing failures and empty listings do nothing.
///
/// The first check of such a file refreshes the whole index of Git, so one
/// more listing then drops all others. Otherwise a home that was copied or
/// restored, where that is every file, starts two programs for each of them.
pub fn normalize_dirty_files(prefix: &[OsString]) {
    let list = || git_lines(prefix, &["diff-files", "--name-only"]);
    let files = list();
    let mut still_listed: Option<HashSet<String>> = None;
    for file in &files {
        if file.is_empty()
            || still_listed
                .as_ref()
                .is_some_and(|listed| !listed.contains(file))
        {
            continue;
        }
        if git_quiet_ok(
            prefix,
            &[&DIFF_CONTENT[..], &["--", &literal_path(file)]].concat(),
        ) {
            let _ = run_git(prefix, &["checkout", "--", &literal_path(file)]);
            if still_listed.is_none() && files.len() > 1 {
                still_listed = Some(list().into_iter().collect());
            }
        }
    }
}

/// `_normalize_repo`: normalize one repository by kind. A missing
/// base is a no-op (the shell's `_base_git` fails, failing the
/// listing the same way).
pub fn normalize_repo(kind: RepoKind, path: &str, base: Option<&[OsString]>) {
    match kind {
        RepoKind::Base => {
            if let Some(prefix) = base {
                normalize_dirty_files(prefix);
            }
        }
        RepoKind::Overlay => {
            let prefix = [OsString::from("-C"), OsString::from(path)];
            normalize_dirty_files(&prefix);
        }
    }
}

/// `_normalize_filtered`: normalize the base repository and every
/// git-synchronized overlay worktree. Always succeeds silently.
pub fn normalize_filtered(base: Option<&[OsString]>, overlays: &[String]) {
    if base.is_some() {
        normalize_repo(RepoKind::Base, "", base);
    }
    for entry in overlays {
        let (path, sync) = overlay_path_sync(entry);
        if sync != "git" {
            continue;
        }
        if !is_worktree(Path::new(&path)) {
            continue;
        }
        normalize_repo(RepoKind::Overlay, &path, base);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_fetch_leaves_the_repository_dirty_and_is_reported() {
        let stalled = crate::repos_pull_support::tests::StalledRemote::new("dirty-stalled");
        std::fs::write(stalled.work.join("tracked"), "edit\n").expect("edit");
        let mut warnings = Vec::new();
        assert!(!resolve_one(
            &stalled.work.to_string_lossy(),
            &stalled.prefix(),
            std::time::Duration::from_secs(2),
            &mut warnings,
        ));
        assert_eq!(
            String::from_utf8(warnings).expect("UTF-8"),
            format!(
                "  warning: {}: fetch stopped: nothing arrived for 2 seconds ('dot fetch' has no limit)\n",
                stalled.work.display()
            )
        );
        stalled.assert_transport_ended();
    }

    #[test]
    fn a_partial_clone_whose_remote_falls_silent_after_the_fetch_stays_dirty() {
        use crate::repos_pull_support::tests::{answer_once, partial_clone};

        let (stalled, partial, _) = partial_clone("dirty-partial-later");
        std::fs::write(partial.join("tracked"), "two\n").expect("edit");
        answer_once(&stalled, &partial);
        let prefix = [OsString::from("-C"), partial.clone().into_os_string()];
        let mut warnings = Vec::new();
        assert!(!resolve_one(
            &partial.to_string_lossy(),
            &prefix,
            std::time::Duration::from_secs(2),
            &mut warnings,
        ));
        let warnings = String::from_utf8(warnings).expect("UTF-8");
        assert_eq!(warnings.matches("nothing arrived").count(), 1, "{warnings}");
        assert_eq!(stalled.connections(), 1);
    }

    #[test]
    fn a_partial_clone_does_not_wait_for_a_dead_remote_to_compare_files() {
        let (stalled, partial, _) =
            crate::repos_pull_support::tests::partial_clone("dirty-partial");
        // The same as upstream, so only a look at its version could tell more.
        std::fs::write(partial.join("tracked"), "two\n").expect("edit");
        let url = ["remote", "set-url", "origin", "ssh://example.invalid/repo"];
        let prefix = [OsString::from("-C"), partial.clone().into_os_string()];
        assert!(git_quiet_ok(&prefix, &url));
        let started = std::time::Instant::now();
        let mut warnings = Vec::new();
        assert!(!resolve_one(
            &partial.to_string_lossy(),
            &prefix,
            std::time::Duration::from_secs(2),
            &mut warnings,
        ));
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
        let warnings = String::from_utf8(warnings).expect("UTF-8");
        assert_eq!(warnings.matches("nothing arrived").count(), 1, "{warnings}");
        stalled.assert_transport_ended();
    }
}
