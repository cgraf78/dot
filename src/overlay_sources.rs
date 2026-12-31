//! Which installed overlays cannot be read right now.
//!
//! "The overlay no longer ships this file" and "nobody can read the overlay"
//! look alike to a run that only lists files, but they need opposite answers:
//! the first removes a link, the second must keep it. This module tells them
//! apart for overlays that are still selected, from the links the committed
//! manifests record. An overlay without a live recorded link was never
//! installed (or its links were deleted by hand) and is never reported. Nor
//! is one without any file, which nothing here can tell from a new one.
//!
//! A healthy overlay costs one `lstat` per recorded link; Git runs only for an
//! overlay none of whose recorded files is there.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;

use crate::repos_link_all::{last_records, record_intact};
use crate::repos_overlays::ManifestRecord;
use crate::repos_pull_fleet::parse_overlay;

/// One installed, selected overlay whose files cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable {
    /// Overlay name.
    pub name: String,
    /// What is wrong, for people: a sentence part without the name.
    pub detail: String,
}

/// The links the committed manifests record, per overlay.
pub struct Installed<'a> {
    home: &'a str,
    records: HashMap<String, Vec<ManifestRecord>>,
}

impl<'a> Installed<'a> {
    /// Read `manifests`; one that is absent or malformed records nothing.
    pub fn read(home: &'a str, manifests: &[String]) -> Self {
        let mut records: HashMap<String, Vec<ManifestRecord>> = HashMap::new();
        for manifest in manifests {
            for record in last_records(manifest) {
                records
                    .entry(record.owner.clone())
                    .or_default()
                    .push(record);
            }
        }
        Self { home, records }
    }

    /// Paths of `name` that still are links with exactly the recorded target.
    /// When all of them are plain files instead, the base has them back while
    /// the overlay is away (see `carry_skipped` in the link phase): all paths.
    fn live(&self, name: &str) -> Vec<&str> {
        let Some(records) = self.records.get(name) else {
            return Vec::new();
        };
        let live: Vec<&str> = records
            .iter()
            .filter(|record| record_intact(self.home, record))
            .map(|record| record.rel.as_str())
            .collect();
        let handed_back = |record: &ManifestRecord| {
            std::fs::symlink_metadata(Path::new(self.home).join(&record.rel))
                .is_ok_and(|meta| meta.is_file())
        };
        if live.is_empty() && records.iter().all(handed_back) {
            return records.iter().map(|record| record.rel.as_str()).collect();
        }
        live
    }

    /// Whether `name` is installed here.
    pub fn has_links(&self, name: &str) -> bool {
        !self.live(name).is_empty()
    }

    /// Why the files behind the live links of the active overlay `name` with
    /// its checkout at `path` cannot be read; `None` when they can.
    pub fn fault(&self, name: &str, path: &str, sync: &str) -> Option<String> {
        // The records alone clear a healthy overlay; only then ask which of
        // its links still exist, which costs as much again.
        let recorded: Vec<&str> = self
            .records
            .get(name)?
            .iter()
            .map(|record| record.rel.as_str())
            .collect();
        fault(path, sync, &recorded)?;
        let live = self.live(name);
        if live.is_empty() {
            return None;
        }
        fault(path, sync, &live)
    }
}

/// Every record of `eligible` that owns a live link and cannot be read.
/// `active` holds the eligible records with a usable checkout.
pub fn unreadable(
    home: &str,
    manifests: &[String],
    eligible: &[String],
    active: &[String],
) -> Vec<Unreadable> {
    let installed = Installed::read(home, manifests);
    eligible
        .iter()
        .filter_map(|record| {
            let overlay = parse_overlay(record);
            let detail = if active.contains(record) {
                installed.fault(overlay.name, overlay.path, overlay.sync)?
            } else if installed.has_links(overlay.name) {
                unusable(overlay.path)
            } else {
                return None;
            };
            Some(Unreadable {
                name: overlay.name.to_string(),
                detail,
            })
        })
        .collect()
}

/// Why an overlay without a usable checkout has none.
fn unusable(path: &str) -> String {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            format!("checkout is missing: {path}")
        }
        Err(error) => format!("checkout cannot be read: {path}: {error}"),
        Ok(_) => format!(
            "checkout cannot be used (no Git worktree, or not the origin its descriptor names): {path}"
        ),
    }
}

/// Whether the files behind the recorded links `rels` of the checkout at
/// `path` cannot be read, and why. `None` when they can, or when the overlay
/// really no longer ships them.
fn fault(path: &str, sync: &str, rels: &[&str]) -> Option<String> {
    // The link phase itself refuses a local source it cannot walk.
    if sync != "git" {
        return None;
    }
    let home = Path::new(path).join("home");
    let real = match std::fs::symlink_metadata(&home) {
        Ok(meta) => meta.file_type().is_dir(),
        Err(error) if gone(&error) => false,
        Err(error) => return Some(cannot_read(&home, &error)),
    };
    if real {
        let mut found = false;
        for rel in rels {
            let source = home.join(rel);
            match std::fs::symlink_metadata(&source) {
                Ok(_) => found = true,
                Err(error) if gone(&error) => {}
                Err(error) => return Some(cannot_read(&source, &error)),
            }
        }
        // A missing file beside others was deleted, not hidden.
        if found || holds_file(&home) {
            return None;
        }
    }
    tracks_any(Path::new(path), rels).then(|| format!("files are missing below {}", home.display()))
}

/// Whether anything but directories lies below `dir`. One that cannot be
/// listed holds nothing here: its files count as missing, and Git decides.
fn holds_file(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(entry.path()),
                _ => return true,
            }
        }
    }
    false
}

fn cannot_read(path: &Path, error: &std::io::Error) -> String {
    format!("files cannot be read: {}: {error}", path.display())
}

/// The path does not exist, as opposed to one nobody can look at.
pub(crate) fn gone(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Whether the index of `checkout` still tracks one of `rels` below `home/`,
/// itself or through the submodule that holds it.
/// Entries a sparse checkout left out on purpose do not count. True as well
/// when Git cannot say, because the answer decides about removing links.
fn tracks_any(checkout: &Path, rels: &[&str]) -> bool {
    let output = crate::overlays::retry_once(|| {
        let mut command = crate::init_client_identity::host_git_command();
        crate::temp::scrub_repository_selectors(&mut command);
        command
            .arg("-C")
            .arg(checkout)
            .args(["ls-files", "-t", "-z", "--cached", "--", "home"]);
        crate::cleanup::run_session_output(
            command,
            None,
            crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
            crate::cleanup::LingerPolicy::Detach,
        )
    });
    let Ok(output) = output else {
        return true;
    };
    if !output.status.success() {
        return true;
    }
    if output.stdout.is_empty() {
        // A deleted index lists nothing and exits zero.
        return crate::repos_link_prep::index_exists(checkout) != Some(true);
    }
    output.stdout.split(|byte| *byte == 0).any(|entry| {
        entry
            .strip_prefix(b"S ")
            .is_none()
            .then(|| entry.get(2..))
            .flatten()
            .and_then(|path| path.strip_prefix(b"home/"))
            .is_some_and(|path| {
                rels.iter().any(|rel| {
                    rel.as_bytes()
                        .strip_prefix(path)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
                })
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let mut command = crate::init_client_identity::host_git_command();
        crate::temp::scrub_repository_selectors(&mut command);
        let status = command
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    }

    /// A checkout that ships `one` and `dir/two`, and a check of both.
    fn checkout(label: &str) -> (dot_test_support::TempDir, impl Fn() -> Option<String>) {
        let scope = dot_test_support::TempDir::new(label).expect("scope");
        std::fs::create_dir_all(scope.path().join("home/dir")).expect("home");
        for rel in ["home/one", "home/dir/two"] {
            std::fs::write(scope.path().join(rel), rel).expect("file");
        }
        git(scope.path(), &["init", "-q"]);
        git(scope.path(), &["add", "-A"]);
        git(scope.path(), &["commit", "-qm", "seed"]);
        let path = scope.path().to_string_lossy().into_owned();
        let check = move || fault(&path, "git", &["one", "dir/two"]);
        (scope, check)
    }

    #[test]
    fn a_deleted_file_is_not_a_fault_but_all_of_them_are() {
        let (scope, check) = checkout("overlay-sources-deleted");
        assert_eq!(check(), None);
        std::fs::remove_file(scope.path().join("home/one")).expect("delete one");
        assert_eq!(check(), None, "one file was deleted");
        std::fs::remove_file(scope.path().join("home/dir/two")).expect("delete two");
        assert!(check().is_some(), "the index still tracks both");
        git(scope.path(), &["add", "-A"]);
        assert_eq!(check(), None, "the overlay really ships nothing");
    }

    #[test]
    fn deleted_files_beside_an_unlinked_one_are_not_a_fault() {
        let (scope, check) = checkout("overlay-sources-beside");
        std::fs::write(scope.path().join("home/dir/new"), "").expect("untracked");
        for rel in ["home/one", "home/dir/two"] {
            std::fs::remove_file(scope.path().join(rel)).expect("delete");
        }
        assert_eq!(check(), None);
    }

    #[test]
    fn a_lost_submodule_is_a_fault() {
        let (inner, _) = checkout("overlay-sources-inner");
        let (scope, _) = checkout("overlay-sources-outer");
        let url = inner.path().to_string_lossy().into_owned();
        git(
            scope.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &url,
                "home/sub",
            ],
        );
        let path = scope.path().to_string_lossy().into_owned();
        let check = || fault(&path, "git", &["sub/home/one"]);
        assert_eq!(check(), None);
        std::fs::rename(scope.path().join("home"), scope.path().join("away")).expect("lose home");
        assert!(check().is_some());
    }

    #[test]
    fn an_index_git_cannot_read_is_a_fault() {
        let (scope, check) = checkout("overlay-sources-index");
        std::fs::remove_dir_all(scope.path().join("home")).expect("lose home");
        let index = scope.path().join(".git/index");
        std::fs::write(&index, "not an index").expect("damage index");
        assert!(check().is_some(), "Git fails");
        std::fs::remove_file(&index).expect("lose index");
        assert!(check().is_some(), "Git lists nothing");
    }

    #[test]
    fn a_checkout_nobody_can_enter_is_a_fault() {
        use std::os::unix::fs::PermissionsExt as _;
        let (scope, check) = checkout("overlay-sources-locked");
        let mode = |mode| {
            std::fs::set_permissions(scope.path(), std::fs::Permissions::from_mode(mode))
                .expect("mode");
        };
        mode(0o600);
        let found = check();
        let root = std::fs::symlink_metadata(scope.path().join("home")).is_ok();
        mode(0o755);
        // Root enters it all the same.
        assert!(root || found.is_some_and(|detail| detail.contains("cannot be read")));
    }

    #[test]
    fn a_local_source_is_left_to_the_link_phase() {
        let (scope, _) = checkout("overlay-sources-local");
        std::fs::remove_dir_all(scope.path().join("home")).expect("lose home");
        let path = scope.path().to_string_lossy();
        assert_eq!(fault(&path, "none", &["one"]), None);
    }

    #[test]
    fn files_a_sparse_checkout_leaves_out_are_not_a_fault() {
        let (scope, check) = checkout("overlay-sources-sparse");
        std::fs::write(scope.path().join("other"), "").expect("other");
        git(scope.path(), &["add", "-A"]);
        git(scope.path(), &["commit", "-qm", "other"]);
        git(
            scope.path(),
            &["sparse-checkout", "set", "--no-cone", "/other"],
        );
        assert!(!scope.path().join("home/one").exists(), "sparse");
        assert_eq!(check(), None);
    }
}
