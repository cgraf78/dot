//! Overlay links on base files that a pull is about to change.
//!
//! A file that the base tracks and an overlay ships too is a link into the
//! overlay, and Git is told not to look at it (`skip-worktree`). Git does not
//! update such a file either: it refuses the whole pull, on every run. So Dot
//! takes its own links away just before the pull and sets them again right
//! after it, whatever came of it.

use std::ffi::OsString;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use crate::repos_base::{literal_path, run_git};
use crate::repos_overlays::{
    RestoreInstalledInputs, restore_installed_links, rollback_target, skip_worktree,
};
use crate::repos_pull::PullBaseInputs;
use crate::repos_pull_edits::{names, replaced_dir};

/// Links that were taken away. They are set again when this is dropped. If that
/// does not work, the link phase of this or the next update does it.
pub(crate) struct SuspendedLinks<'a> {
    inputs: &'a PullBaseInputs<'a>,
    rels: Vec<String>,
    targets: Vec<String>,
    /// The directories above, outermost first, with their mode. Git removes one
    /// that gets empty. It has to be as private as before, and a relative link
    /// is only valid with it.
    dirs: Vec<(PathBuf, u32)>,
}

impl<'a> SuspendedLinks<'a> {
    /// Give the base files under `prefix` that a pull of `upstream` changes back
    /// to the base, where Dot has put a link in their place.
    pub(crate) fn suspend(
        inputs: &'a PullBaseInputs<'a>,
        prefix: &[OsString],
        upstream: &str,
    ) -> Self {
        let mut links = Self {
            inputs,
            rels: Vec::new(),
            targets: Vec::new(),
            dirs: Vec::new(),
        };
        let Some(quarantine) = &inputs.quarantine else {
            return links;
        };
        let home = Path::new(&inputs.base.home);
        let args = ["diff-tree", "-r", "-z", "--name-only", "--no-renames"];
        let changed = names(prefix, &[&args[..], &["HEAD", upstream]].concat());
        for rel in changed.unwrap_or_default() {
            let Ok(rel) = String::from_utf8(rel) else {
                continue;
            };
            let Some(target) = rollback_target(&quarantine.snapshot, &rel) else {
                continue;
            };
            // Only the exact link that Dot has set, and nothing behind a
            // directory that is a link itself: Git would replace that.
            let is_ours = std::fs::read_link(home.join(&rel))
                .is_ok_and(|found| found == Path::new(target))
                && replaced_dir(home, rel.as_bytes()).is_none();
            if is_ours && skip_worktree(inputs.base, &rel) {
                links.targets.push(target.to_string());
                links.rels.push(rel);
            }
        }
        if links.rels.is_empty() {
            return links;
        }
        links.dirs = dirs_above(home, &links.rels);
        // All at once: a kill between the two steps leaves links that look like
        // edits until they are marked again. If a step fails, the pull refuses,
        // as it would have without this.
        let rels: Vec<&str> = links.rels.iter().map(String::as_str).collect();
        let _ = run_git(
            prefix,
            &[&["update-index", "--no-skip-worktree", "--"], &rels[..]].concat(),
        );
        let paths: Vec<String> = rels.iter().map(|rel| literal_path(rel)).collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let _ = run_git(prefix, &[&["checkout", "--"], &paths[..]].concat());
        links
    }
}

/// Every directory between `home` and one of `rels`, with its mode.
fn dirs_above(home: &Path, rels: &[String]) -> Vec<(PathBuf, u32)> {
    let above = |rel: &String| {
        let dirs = Path::new(rel).ancestors().skip(1);
        dirs.filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| home.join(dir))
            .collect::<Vec<_>>()
    };
    let mut dirs: Vec<PathBuf> = rels.iter().flat_map(above).collect();
    dirs.sort();
    dirs.dedup();
    dirs.into_iter()
        .filter_map(|dir| {
            let found = dir.symlink_metadata().ok()?;
            Some((dir, found.permissions().mode() & 0o7777))
        })
        .collect()
}

impl Drop for SuspendedLinks<'_> {
    fn drop(&mut self) {
        if self.rels.is_empty() {
            return;
        }
        for (dir, mode) in &self.dirs {
            // Private from the start, and only if it is gone.
            if std::fs::DirBuilder::new().mode(0o700).create(dir).is_ok() {
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(*mode));
            }
        }
        restore_installed_links(&RestoreInstalledInputs {
            base: self.inputs.base,
            home: &self.inputs.base.home,
            rels: &self.rels,
            targets: &self.targets,
            overlays: self.inputs.overlays,
            dest: self.inputs.dest,
            manifest: self.inputs.manifest,
            legacy_manifest: self.inputs.legacy_manifest,
            euid: self.inputs.euid,
            tool: self.inputs.tool,
        });
    }
}
