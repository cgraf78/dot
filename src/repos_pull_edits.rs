//! The user's uncommitted edits in a checkout that is about to be pulled.
//!
//! An edited file belongs to the user until the edit is committed or undone. So
//! Dot never stashes: applying a stash again can leave conflict markers in the
//! live file, bring back a file that was deleted, and drop what replaced a
//! tracked file or directory. A checkout without edits is rebased. One with
//! edits is only moved to another commit, which Git does without touching edited
//! files, and not at all if the update changes them. Commits that the upstream
//! does not have are replayed beforehand, in a work tree of their own.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use crate::repos_base::{literal_path, run_git, run_git_apart};
use crate::repos_pull::{
    NO_HOOKS, absolute_git_dir, fast_forward_command, git_hint, rebase_command, throttled,
};

/// How a skipped pull and its record name edits that block it.
pub(crate) const LOCAL_EDITS: &str = "local edits block the pull";

/// The work tree in the Git directory where commits are replayed. The name is
/// fixed, so the next update removes one that a kill has left.
const REPLAY: &str = "dot-replay";

/// The message of a [`Replayed::bridge`], by which [`settle_interrupted`] knows
/// one.
const BRIDGE: &str = "dot update: replayed";

/// Settings that must not count for that work tree and what is done in it. The
/// user's branches stay where they are, no process stays behind, and Git writes
/// no extension into the repository that an older one does not know.
const REPLAY_CONFIG: [&str; 6] = [
    "-c",
    "rebase.updateRefs=false",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "worktree.useRelativePaths=false",
];

/// What the edits mean for the pull.
enum Obstacle {
    /// Nothing: there are no edits.
    Unedited,
    /// Nothing, if the checkout is only moved. These files have the new version
    /// already.
    Beside(Vec<String>),
    /// The update changes these edited files.
    Changed(Vec<String>),
    /// These files are edited, and there are commits that the upstream does not
    /// have, the user's own or some that it has dropped, which cannot be
    /// replayed on it.
    Commits(Vec<String>),
}

/// The commits that the upstream does not have, replayed on it.
struct Replayed {
    /// The last of the new commits.
    tip: String,
    /// A merge of the old commits with the new ones that has the files of `tip`.
    /// The checkout can be moved forward to it: Git refuses if it has got another
    /// commit since, and there is no moment with files that do not belong to the
    /// branch.
    bridge: String,
}

/// The edits in one checkout, seen from the update it is about to get.
pub(crate) struct LocalEdits {
    obstacle: Obstacle,
    /// Where the pull leads, if that is not the upstream itself.
    replayed: Option<Replayed>,
    /// Per-worktree git dir for the cron throttle.
    git_dir: Option<PathBuf>,
}

impl LocalEdits {
    /// Compare the edits under `prefix` with what a pull of `upstream` brings.
    /// `extra_args` are for a rebase.
    pub(crate) fn find(prefix: &[OsString], upstream: &str, extra_args: &[OsString]) -> Self {
        let (obstacle, replayed) = obstacle(prefix, upstream, extra_args);
        let git_dir = match obstacle {
            Obstacle::Changed(_) | Obstacle::Commits(_) => absolute_git_dir(prefix),
            Obstacle::Unedited | Obstacle::Beside(_) => None,
        };
        Self {
            obstacle,
            replayed,
            git_dir,
        }
    }

    /// The commit whose files the pull of `upstream` brings.
    pub(crate) fn target<'a>(&'a self, upstream: &'a str) -> &'a str {
        self.replayed
            .as_ref()
            .map_or(upstream, |replayed| &replayed.bridge)
    }

    /// The files that keep the checkout from being pulled.
    fn blocking(&self) -> &[String] {
        match &self.obstacle {
            Obstacle::Changed(paths) | Obstacle::Commits(paths) => paths,
            Obstacle::Unedited | Obstacle::Beside(_) => &[],
        }
    }

    /// Whether the checkout has to stay as it is.
    pub(crate) fn block(&self) -> bool {
        !self.blocking().is_empty()
    }

    /// The command that pulls `upstream`. `extra_args` are for a rebase.
    pub(crate) fn pull_command(
        &self,
        prefix: &[OsString],
        upstream: &str,
        extra_args: &[OsString],
    ) -> Vec<OsString> {
        match self.obstacle {
            Obstacle::Unedited => rebase_command(prefix, upstream, extra_args),
            _ => {
                let head = run_git(prefix, &["symbolic-ref", "--quiet", "HEAD"])
                    .and_then(|output| String::from_utf8(output.stdout).ok())
                    .unwrap_or_default();
                let branch = head.trim_end().trim_start_matches("refs/heads/");
                fast_forward_command(prefix, branch, self.target(upstream))
            }
        }
    }

    /// Just before the pull: Git moves a checkout past a file that has the new
    /// version already only if the index has it too.
    pub(crate) fn prepare(&self, prefix: &[OsString], upstream: &str) {
        if let Obstacle::Beside(arrived) = &self.obstacle {
            for path in arrived {
                let path = literal_path(path);
                let target = self.target(upstream);
                let _ = run_git(prefix, &["reset", "--quiet", target, "--", &path]);
            }
        }
    }

    /// After the pull: leave the bridge for the replayed commits, which have the
    /// same files. If this fails, the next update does it.
    pub(crate) fn settle(&self, prefix: &[OsString]) {
        if let Some(Replayed { tip, bridge }) = &self.replayed {
            leave_bridge(prefix, tip, bridge);
        }
    }

    /// Warning tail that names the files.
    pub(crate) fn describe(&self, prefix: &[OsString]) -> String {
        let files = self.blocking().join(", ");
        let hint = git_hint(prefix, "diff HEAD");
        if matches!(self.obstacle, Obstacle::Commits(_)) {
            return format!(
                "is not updated, because it has commits that cannot be replayed on its upstream, and also uncommitted edits: {files}; commit or undo the edits (see {hint})"
            );
        }
        format!(
            "is not updated, because the update changes files with local edits: {files}; commit or undo the edits (see {hint})"
        )
    }

    /// The reason for the update's records.
    pub(crate) fn detail(&self) -> String {
        format!("{LOCAL_EDITS}: {}", self.blocking().join(", "))
    }

    /// Whether to print the warning now. Cron repeats it daily, because nothing
    /// arrives any more until the user acts.
    pub(crate) fn warn_now(&self, quiet: bool) -> bool {
        let day = crate::update_engine::now_secs() / 86_400;
        let key = format!("LocalEdits {day} {}\n", self.blocking().join("\0"));
        throttled(self.git_dir.as_deref(), &key, quiet)
    }
}

/// Let the branch at `bridge` point to `tip`. Refused if it has moved on.
fn leave_bridge(prefix: &[OsString], tip: &str, bridge: &str) {
    let hookless: Vec<OsString> = NO_HOOKS.iter().map(OsString::from).collect();
    let args = ["update-ref", "-m", BRIDGE, "HEAD", tip, bridge];
    let _ = run_git(&[&hookless, prefix].concat(), &args);
}

/// If the checkout is still at the bridge of a replay, because the update was
/// interrupted, take that last step now. Otherwise the next rebase would find
/// the commits twice, as they were and as they are now, and they could be in
/// conflict with each other. A bridge that `upstream` has got stays.
pub(crate) fn settle_interrupted(prefix: &[OsString], upstream: &str) {
    let show = |commit: &str, format: &str| {
        let output = run_git(
            prefix,
            &["log", "-1", "--no-show-signature", format, commit, "--"],
        )
        .filter(|output| output.status.success())?;
        String::from_utf8(output.stdout).ok()
    };
    let Some(found) = show("HEAD", "--format=%H %P %T%n%B") else {
        return;
    };
    let Some((ids, message)) = found.split_once('\n') else {
        return;
    };
    let &[bridge, _, tip, tree] = &ids.split(' ').collect::<Vec<_>>()[..] else {
        return;
    };
    let is_bridge = message.trim_end() == BRIDGE
        && show(tip, "--format=%T").is_some_and(|files| files.trim_end() == tree);
    let is_shared = || {
        run_git(prefix, &["merge-base", "--is-ancestor", bridge, upstream])
            .is_none_or(|output| output.status.success())
    };
    if is_bridge && !is_shared() {
        leave_bridge(prefix, tip, bridge);
    }
}

fn obstacle(
    prefix: &[OsString],
    upstream: &str,
    extra_args: &[OsString],
) -> (Obstacle, Option<Replayed>) {
    let edited = || {
        // Dot does not update submodules, so one that is behind is no edit.
        let args = ["--name-only", "-z", "--ignore-submodules=all", "HEAD"];
        let list = |more: &[&str]| {
            names(prefix, &[&["diff-index"], more, &args[..]].concat()).unwrap_or_default()
        };
        let mut found = list(&[]);
        // A new file that was staged and then deleted is only in the index.
        let staged = list(&["--cached"]);
        found.extend(staged);
        found.sort();
        found.dedup();
        found
    };
    if edited().is_empty() {
        return (Obstacle::Unedited, None);
    }
    // Without a refresh, a file that only has a new time counts too.
    let _ = run_git(prefix, &["update-index", "-q", "--refresh"]);
    let edited = edited();
    if edited.is_empty() {
        return (Obstacle::Unedited, None);
    }
    let text = |paths: Vec<Vec<u8>>| -> Vec<String> {
        let lossy = |path: Vec<u8>| String::from_utf8_lossy(&path).into_owned();
        paths.into_iter().map(lossy).collect()
    };
    let behind = ["merge-base", "--is-ancestor", "HEAD", upstream];
    let replayed = if run_git(prefix, &behind).is_some_and(|output| output.status.success()) {
        None
    } else {
        let Some(replayed) = replay(prefix, upstream, extra_args) else {
            return (Obstacle::Commits(text(edited)), None);
        };
        Some(replayed)
    };
    let target = replayed
        .as_ref()
        .map_or(upstream, |replayed| &replayed.bridge);
    let args = ["diff-tree", "-r", "-z", "--name-only", "--no-renames"];
    let Some(changed) = names(prefix, &[&args[..], &["HEAD", target]].concat()) else {
        return (Obstacle::Changed(text(edited)), None);
    };
    let Some(root) = work_tree(prefix) else {
        return (Obstacle::Changed(text(edited)), None);
    };
    let mut arrived = Vec::new();
    let mut blocking = Vec::new();
    for path in edited {
        let replaced = replaced_dir(&root, &path);
        if replaced.is_some_and(|dir| changed.iter().any(|other| overlap(dir, other))) {
            blocking.push(path);
        } else if changed.iter().any(|other| overlap(&path, other)) {
            // A name that is not UTF-8 cannot be passed on: assume the worst.
            let has_it = std::str::from_utf8(&path).is_ok_and(|path| {
                crate::repos_dirty::has_version(prefix, target, path)
                    && !holds_other_version(prefix, target, path)
            });
            if has_it {
                arrived.push(path);
            } else {
                blocking.push(path);
            }
        }
    }
    if blocking.is_empty() {
        (Obstacle::Beside(text(arrived)), replayed)
    } else {
        (Obstacle::Changed(text(blocking)), None)
    }
}

/// Whether the index has a version of `path` that is neither that of HEAD nor
/// that of `target`, so that it would be lost.
fn holds_other_version(prefix: &[OsString], target: &str, path: &str) -> bool {
    let path = literal_path(path);
    ["HEAD", target].iter().all(|version| {
        let args = ["diff-index", "--cached", "--quiet", version, "--", &path];
        !run_git(prefix, &args).is_some_and(|output| output.status.success())
    })
}

/// Rebase the commits of the checkout on `upstream` in a work tree of its own,
/// so that neither the checkout nor its edits are touched. `None` if that fails,
/// or if merges are among them that decided something: a rebase drops them.
fn replay(prefix: &[OsString], upstream: &str, extra_args: &[OsString]) -> Option<Replayed> {
    let git = |prefix: &[OsString], args: &[&str]| {
        let output = run_git_apart(prefix, args).filter(|output| output.status.success())?;
        String::from_utf8(output.stdout).ok()
    };
    let id = |prefix: &[OsString], args: &[&str]| {
        git(prefix, args).map(|found| found.trim_end().to_string())
    };
    let head = id(prefix, &["rev-parse", "--verify", "HEAD"])?;
    // `@{upstream}` means nothing in the other work tree.
    let onto = id(prefix, &["rev-parse", "--verify", upstream])?;
    let tree = |commit: &str| format!("{commit}^{{tree}}");
    let merges = format!("{onto}..{head}");
    let has_merges = !git(prefix, &["rev-list", "--merges", "-n1", &merges])?.is_empty();
    let git_dir = absolute_git_dir(prefix)?;
    discard_leftovers(prefix, &git_dir);
    let dir = git_dir.join(REPLAY);
    let path = dir.to_str()?;
    let extra: Option<Vec<&str>> = extra_args.iter().map(|arg| arg.to_str()).collect();
    // The copy of a private file is private too.
    std::fs::DirBuilder::new().mode(0o700).create(&dir).ok()?;
    let main = replay_prefix(prefix);
    // Both are named, because a setting can lead Git from one to the other: a
    // rebase in the live files is what this has to avoid.
    let other = replay_prefix(&[
        format!("--git-dir={path}/.git").into(),
        format!("--work-tree={path}").into(),
    ]);
    // Forced twice, because Git may still know, and have locked, a directory
    // that is gone.
    let add = [
        "worktree", "add", "--force", "--force", "--detach", path, &head,
    ];
    let replayed = extra.and_then(|extra| {
        git(&main, &add)?;
        // The commits after `base` have to give the same without the merges.
        let is_same_alone = |base: &str| {
            let alone = [
                "rebase",
                "--quiet",
                "--no-autostash",
                "--force-rebase",
                base,
            ];
            let files = |commit: &str| id(&other, &["rev-parse", "--verify", &tree(commit)]);
            let done = git(&other, &["checkout", "--quiet", "--detach", &head]).is_some()
                && git(&other, &alone).is_some();
            done && files("HEAD").is_some_and(|found| files(&head) == Some(found))
        };
        let mut range = vec![onto.as_str()];
        let known;
        if has_merges {
            let base = id(prefix, &["merge-base", &head, &onto]);
            if !base.is_some_and(|base| is_same_alone(&base)) {
                // An upstream that was rewritten can have merges of its own.
                let _ = git(&other, &["rebase", "--abort"]);
                let theirs = format!("{head}..{onto}");
                let ours = ["log", LOG, "--first-parent", "--reverse", &merges, "--"];
                known = last_known(
                    &git(&other, &["log", LOG, &theirs, "--"])?,
                    &git(&other, &ours)?,
                )?;
                if known != head && !is_same_alone(&known) {
                    return None;
                }
                range = vec!["--onto", &onto, &known];
            }
            git(&other, &["checkout", "--quiet", "--detach", &head])?;
        }
        let rebase = ["rebase", "--quiet", "--no-autostash"];
        git(&other, &[&rebase[..], &range, &extra].concat())?;
        let tip = id(&other, &["rev-parse", "--verify", "HEAD"])?;
        let files = tree(&tip);
        let commit = ["commit-tree", "-p", &head, "-p", &tip, "-m", BRIDGE, &files];
        let bridge = id(&other, &commit)?;
        Some(Replayed { tip, bridge })
    });
    discard_leftovers(prefix, &git_dir);
    replayed
}

/// What [`last_known`] reads: a commit, then its files, author date and title.
const LOG: &str = "--format=%H %T %at %s";

/// The last of the commits at the start of `ours`, oldest first, that are all in
/// `theirs` too, although under other names, because the upstream was rewritten.
///
/// Its old commits come before the first one of the user, so this ends there. A
/// later commit does not count: the user can have taken back or picked again one
/// of the upstream, and it then has the same files, date and title.
fn last_known(theirs: &str, ours: &str) -> Option<String> {
    let mut theirs: Vec<&str> = theirs
        .lines()
        .filter_map(|line| Some(line.split_once(' ')?.1))
        .collect();
    let mut last = None;
    for (commit, what) in ours.lines().filter_map(|line| line.split_once(' ')) {
        // The other side is newest first, so its oldest one is likely the next.
        let Some(found) = theirs.iter().rposition(|other| *other == what) else {
            break;
        };
        theirs.remove(found);
        last = Some(commit.to_string());
    }
    last
}

/// `prefix` for Git commands around a replay.
fn replay_prefix(prefix: &[OsString]) -> Vec<OsString> {
    let config = NO_HOOKS.iter().chain(&REPLAY_CONFIG).map(OsString::from);
    config.chain(prefix.iter().cloned()).collect()
}

/// Remove the work tree of a replay, which may be one that a kill has left, from
/// the Git directory `git_dir`.
pub(crate) fn discard_leftovers(prefix: &[OsString], git_dir: &Path) {
    let dir = git_dir.join(REPLAY);
    if dir.symlink_metadata().is_err() {
        return;
    }
    if let Some(path) = dir.to_str() {
        // Twice, because Git locks it while it is filled.
        let remove = ["worktree", "remove", "--force", "--force", path];
        let _ = run_git_apart(&replay_prefix(prefix), &remove);
    }
    // One that Git does not know, or that a signal keeps it from removing.
    let _ = std::fs::remove_dir_all(&dir);
}

/// The directory above the tracked `path` that the user has replaced by a file
/// or a link. Git takes that for an untracked file in the way of what the update
/// adds there, and Dot would move it to the backups.
pub(crate) fn replaced_dir<'a>(root: &Path, path: &'a [u8]) -> Option<&'a [u8]> {
    let slashes = path.iter().enumerate().filter(|(_, byte)| **byte == b'/');
    slashes.map(|(end, _)| &path[..end]).find(|dir| {
        root.join(OsStr::from_bytes(dir))
            .symlink_metadata()
            .is_ok_and(|found| !found.is_dir())
    })
}

pub(crate) fn work_tree(prefix: &[OsString]) -> Option<PathBuf> {
    let output = run_git(prefix, &["rev-parse", "--show-toplevel"])
        .filter(|output| output.status.success())?;
    let root = output.stdout.strip_suffix(b"\n")?;
    Some(PathBuf::from(OsStr::from_bytes(root)))
}

/// Whether two paths are the same, or one is a directory above the other. Only
/// one of them can exist then.
fn overlap(one: &[u8], other: &[u8]) -> bool {
    let above = |dir: &[u8], path: &[u8]| {
        path.strip_prefix(dir)
            .is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
    };
    above(one, other) || above(other, one)
}

/// The NUL-terminated names that a Git command prints, or `None` if it fails.
pub(crate) fn names(prefix: &[OsString], args: &[&str]) -> Option<Vec<Vec<u8>>> {
    let output = run_git(prefix, args).filter(|output| output.status.success())?;
    let names = output.stdout.split(|byte| *byte == 0);
    Some(
        names
            .filter(|name| !name.is_empty())
            .map(<[u8]>::to_vec)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::last_known;

    #[test]
    fn only_the_first_commits_can_be_those_of_a_rewritten_upstream() {
        let theirs = "n3 news\nn2 set\nn1 first\n";
        let known = |ours| last_known(theirs, ours);
        assert_eq!(known("o1 first\no2 set\n").as_deref(), Some("o2"));
        assert_eq!(known("o1 first\no2 set\nm1 mine\n").as_deref(), Some("o2"));
        // Picked again after the user took it back, or picked at all.
        let again = "o1 first\no2 set\nm1 unset\nm2 set\n";
        assert_eq!(known(again).as_deref(), Some("o2"));
        assert_eq!(known("o1 first\no2 set\nm1 set\n").as_deref(), Some("o2"));
        assert_eq!(known("m1 mine\nm2 set\n"), None);
        assert_eq!(known(""), None);
    }
}
