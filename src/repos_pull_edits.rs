//! The user's uncommitted edits in a checkout that is about to be pulled.
//!
//! An edited file belongs to the user until the edit is committed or undone. So
//! Dot never stashes: applying a stash again can leave conflict markers in the
//! live file, bring back a file that was deleted, and drop what replaced a
//! tracked file or directory. A checkout without edits is rebased. One with
//! edits is only moved forward, which Git does without touching edited files,
//! and not at all if the update changes them or commits have to be replayed.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::repos_base::{literal_path, run_git};
use crate::repos_pull::{
    absolute_git_dir, fast_forward_command, git_hint, rebase_command, throttled,
};

/// How a skipped pull and its record name edits that block it.
pub(crate) const LOCAL_EDITS: &str = "local edits block the pull";

/// What the edits mean for the pull.
enum Obstacle {
    /// Nothing: there are no edits.
    Unedited,
    /// Nothing, if the checkout is only moved forward. These files have the new
    /// version already.
    Beside(Vec<String>),
    /// The update changes these edited files.
    Changed(Vec<String>),
    /// These files are edited, and there are commits that the upstream does not
    /// have: the user's own, or some that it has dropped.
    Commits(Vec<String>),
}

/// The edits in one checkout, seen from the update it is about to get.
pub(crate) struct LocalEdits {
    obstacle: Obstacle,
    /// Per-worktree git dir for the cron throttle.
    git_dir: Option<PathBuf>,
}

impl LocalEdits {
    /// Compare the edits under `prefix` with what a pull of `upstream` brings.
    pub(crate) fn find(prefix: &[OsString], upstream: &str) -> Self {
        let obstacle = obstacle(prefix, upstream);
        let git_dir = match obstacle {
            Obstacle::Changed(_) | Obstacle::Commits(_) => absolute_git_dir(prefix),
            Obstacle::Unedited | Obstacle::Beside(_) => None,
        };
        Self { obstacle, git_dir }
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

    /// The command that pulls `upstream`. `extra_args` are for a rebase, and
    /// there is none beside edits.
    pub(crate) fn pull_command(
        &self,
        prefix: &[OsString],
        upstream: &str,
        extra_args: &[OsString],
    ) -> Vec<OsString> {
        match self.obstacle {
            Obstacle::Unedited => rebase_command(prefix, upstream, extra_args),
            _ => fast_forward_command(prefix, upstream),
        }
    }

    /// Just before the pull: Git moves a checkout past a file that has the new
    /// version already only if the index has it too.
    pub(crate) fn prepare(&self, prefix: &[OsString], upstream: &str) {
        if let Obstacle::Beside(arrived) = &self.obstacle {
            for path in arrived {
                let path = literal_path(path);
                let _ = run_git(prefix, &["reset", "--quiet", upstream, "--", &path]);
            }
        }
    }

    /// Warning tail that names the files.
    pub(crate) fn describe(&self, prefix: &[OsString]) -> String {
        let files = self.blocking().join(", ");
        let hint = git_hint(prefix, "diff HEAD");
        if matches!(self.obstacle, Obstacle::Commits(_)) {
            return format!(
                "is not updated, because it has commits that its upstream does not have, and also uncommitted edits: {files}; commit or undo the edits (see {hint})"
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

fn obstacle(prefix: &[OsString], upstream: &str) -> Obstacle {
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
        return Obstacle::Unedited;
    }
    // Without a refresh, a file that only has a new time counts too.
    let _ = run_git(prefix, &["update-index", "-q", "--refresh"]);
    let edited = edited();
    if edited.is_empty() {
        return Obstacle::Unedited;
    }
    let text = |paths: Vec<Vec<u8>>| -> Vec<String> {
        let lossy = |path: Vec<u8>| String::from_utf8_lossy(&path).into_owned();
        paths.into_iter().map(lossy).collect()
    };
    let behind = ["merge-base", "--is-ancestor", "HEAD", upstream];
    if !run_git(prefix, &behind).is_some_and(|output| output.status.success()) {
        return Obstacle::Commits(text(edited));
    }
    let args = ["diff-tree", "-r", "-z", "--name-only", "--no-renames"];
    let Some(changed) = names(prefix, &[&args[..], &["HEAD", upstream]].concat()) else {
        return Obstacle::Changed(text(edited));
    };
    let Some(root) = work_tree(prefix) else {
        return Obstacle::Changed(text(edited));
    };
    let mut arrived = Vec::new();
    let mut blocking = Vec::new();
    for path in edited {
        let replaced = replaced_dir(&root, &path);
        if replaced.is_some_and(|dir| changed.iter().any(|other| overlap(dir, other))) {
            blocking.push(path);
        } else if changed.iter().any(|other| overlap(&path, other)) {
            // A name that is not UTF-8 cannot be passed on: assume the worst.
            let has_it = std::str::from_utf8(&path)
                .is_ok_and(|path| crate::repos_dirty::has_version(prefix, upstream, path));
            if has_it {
                arrived.push(path);
            } else {
                blocking.push(path);
            }
        }
    }
    if blocking.is_empty() {
        Obstacle::Beside(text(arrived))
    } else {
        Obstacle::Changed(text(blocking))
    }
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

fn work_tree(prefix: &[OsString]) -> Option<PathBuf> {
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
