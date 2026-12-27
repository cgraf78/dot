//! Native contracts for post-pull path and mode normalization.

use std::ffi::OsString;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use dot::repos_pull_normalize::{
    DirBefore, ParentStatus, UpdatedDirs, normalize_updated_path, normalize_updated_path_parents,
    normalize_updated_paths, snapshot_parent_status, snapshot_updated_path_parents,
};
use dot_test_support::TempDir;

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = dot_test_support::git()
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn stage(root: &Path, relative: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    path
}

fn commit(root: &Path, message: &str) {
    git(root, &["add", "-A"]);
    git(
        root,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            message,
        ],
    );
}

struct Fixture {
    _scope: TempDir,
    home: PathBuf,
    repo: PathBuf,
    before: String,
    after: String,
}

impl Fixture {
    fn new(name: &str) -> Self {
        Self::with_format(name, "sha1")
    }

    fn with_format(name: &str, format: &str) -> Self {
        let scope = TempDir::new(name).unwrap();
        let home = scope.path().join("home");
        let repo = home.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", &format!("--object-format={format}")]);
        stage(&repo, "top.txt", b"a1\n");
        stage(&repo, "sub/keep.txt", b"k\n");
        commit(&repo, "before");
        let before = text(git(&repo, &["rev-parse", "HEAD"]));
        stage(&repo, "top.txt", b"a2\n");
        stage(&repo, "sub/new.txt", b"n\n");
        stage(&repo, "newdir/n.txt", b"d\n");
        commit(&repo, "after");
        let after = text(git(&repo, &["rev-parse", "HEAD"]));
        Self {
            _scope: scope,
            home,
            repo,
            before,
            after,
        }
    }

    fn dirs(&self) -> UpdatedDirs {
        UpdatedDirs::read(&self.prefix(), &self.before, &self.after).unwrap()
    }

    /// Commit what is in the index, unlike [`commit`], which adds everything.
    fn commit_index(&self) -> String {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@t"];
        let args = [&identity[..], &["commit", "-qm", "index"]].concat();
        git(&self.repo, &args);
        self.head()
    }

    fn commit_all(&self) -> String {
        commit(&self.repo, "all");
        self.head()
    }

    fn head(&self) -> String {
        text(git(&self.repo, &["rev-parse", "HEAD"]))
    }

    /// The whole check of the update from `before` to `after`.
    fn accepts(&self, before: &str, after: &str) -> bool {
        let root = self.repo.to_string_lossy();
        let snapshot = snapshot_updated_path_parents(&self.prefix(), &root, before, after).unwrap();
        normalize_updated_paths(
            &self.prefix(),
            &root,
            "overlay",
            before,
            after,
            &snapshot,
            &self.home.to_string_lossy(),
            &[],
            mask(),
        )
    }

    fn prefix(&self) -> Vec<OsString> {
        vec![OsString::from("-C"), self.repo.as_os_str().to_owned()]
    }
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap().trim_end().into()
}
fn mask() -> u32 {
    dot::temp::read_umask().unwrap()
}
fn blob(root: &Path, relative: &str) -> String {
    text(git(root, &["hash-object", "--no-filters", "--", relative]))
}

#[test]
fn snapshot_updated_path_parents_records_each_existing_parent_and_rejects_bad_commits() {
    let fixture = Fixture::new("normalize-snapshot");
    let root = fixture.repo.to_string_lossy();
    let snapshot =
        snapshot_updated_path_parents(&fixture.prefix(), &root, &fixture.before, &fixture.after)
            .unwrap();
    let rows: Vec<Vec<&str>> = snapshot
        .lines()
        .map(|line| line.split('\t').collect())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter().map(|row| row[1]).collect::<Vec<_>>(),
        vec!["newdir", "sub"]
    );
    for row in rows {
        assert_eq!(row.len(), 2);
        let meta = std::fs::symlink_metadata(fixture.repo.join(row[1])).unwrap();
        assert_eq!(row[0], format!("{}:{}", meta.dev(), meta.ino()));
    }
    assert!(
        snapshot_updated_path_parents(&fixture.prefix(), &root, &fixture.before, "no-such-ref")
            .is_none()
    );
}

#[test]
fn updated_dirs_tell_what_each_directory_was_before() {
    let fixture = Fixture::new("normalize-dirs");
    // `...` and `x..HEAD` are ranges to a Git command that takes revisions.
    for path in [
        "a/b c/\u{e9}/deep.txt",
        ".../f",
        "x..HEAD/f",
        "kept/one",
        "same/f",
        "file",
    ] {
        stage(&fixture.repo, path, b"x\n");
    }
    git(&fixture.repo, &["add", "-A"]);
    let gitlink = format!("160000,{},module", fixture.before);
    git(
        &fixture.repo,
        &["update-index", "--add", "--cacheinfo", &gitlink],
    );
    let before = fixture.commit_index();
    std::fs::remove_file(fixture.repo.join("file")).unwrap();
    git(&fixture.repo, &["rm", "-q", "--cached", "module"]);
    for path in [
        "a/b c/\u{e9}/deep.txt",
        ".../f",
        "x..HEAD/f",
        "kept/two",
        "kept/new/f",
        "file/f",
        "module/f",
    ] {
        stage(&fixture.repo, path, b"y\n");
    }
    git(&fixture.repo, &["rm", "-rq", "newdir"]);
    let after = fixture.commit_all();
    let dirs = UpdatedDirs::read(&fixture.prefix(), &before, &after).unwrap();
    for (relative, expected) in [
        ("a", Some(DirBefore::Dir)),
        ("a/b c", Some(DirBefore::Dir)),
        ("a/b c/\u{e9}", Some(DirBefore::Dir)),
        ("...", Some(DirBefore::Dir)),
        ("x..HEAD", Some(DirBefore::Dir)),
        ("kept", Some(DirBefore::Dir)),
        ("kept/new", Some(DirBefore::New)),
        ("file", Some(DirBefore::New)),
        ("module", Some(DirBefore::Submodule)),
        // A file, a directory without a change, one that is gone, and nothing.
        ("kept/two", None),
        ("same", None),
        ("newdir", None),
        ("missing", None),
        ("b c", None),
    ] {
        assert_eq!(dirs.before(relative), expected, "{relative}");
    }
    assert!(UpdatedDirs::read(&fixture.prefix(), "no-such", &after).is_none());
}

#[test]
fn directories_named_like_a_range_are_accepted() {
    // Asked for as `COMMIT:PATH`, such a path had several answers, and every
    // update that changed a file below it was refused.
    let fixture = Fixture::new("normalize-range");
    stage(&fixture.repo, ".../file", b"1\n");
    stage(&fixture.repo, "x..HEAD/file", b"1\n");
    let after = fixture.commit_all();
    assert!(fixture.accepts(&fixture.after, &after));
}

/// A pull creates files and directories with the permissions that the umask of
/// Git allows. The check takes away what Dot's own mask forbids, but only from
/// what the pull created.
#[test]
fn a_pull_clamps_new_directories_and_changed_files_only() {
    let fixture = Fixture::new("normalize-modes");
    let root = fixture.repo.to_string_lossy();
    let mode = |relative: &str| {
        let meta = std::fs::metadata(fixture.repo.join(relative)).unwrap();
        meta.permissions().mode() & 0o777
    };
    let set = |relative: &str, mode: u32| {
        std::fs::set_permissions(
            fixture.repo.join(relative),
            std::fs::Permissions::from_mode(mode),
        )
        .unwrap();
    };
    git(&fixture.repo, &["checkout", "-q", &fixture.before]);
    let snapshot =
        snapshot_updated_path_parents(&fixture.prefix(), &root, &fixture.before, &fixture.after)
            .unwrap();
    git(&fixture.repo, &["checkout", "-q", &fixture.after]);
    set("newdir", 0o777);
    set("sub", 0o777);
    set("newdir/n.txt", 0o666);
    set("sub/keep.txt", 0o666);
    assert!(normalize_updated_paths(
        &fixture.prefix(),
        &root,
        "overlay",
        &fixture.before,
        &fixture.after,
        &snapshot,
        &fixture.home.to_string_lossy(),
        &[],
        0o022,
    ));
    assert_eq!(mode("newdir"), 0o755, "a directory that the pull created");
    assert_eq!(mode("newdir/n.txt"), 0o644, "a file that the pull created");
    assert_eq!(mode("sub"), 0o777, "a directory that was there before");
    assert_eq!(mode("sub/keep.txt"), 0o666, "a file that did not change");
}

/// While these checks run, the checkout has moved but its new files are not
/// linked yet, so they must not start programs per file or folder.
#[test]
fn the_number_of_git_calls_does_not_depend_on_the_number_of_files() {
    let fixture = Fixture::new("normalize-calls");
    let real = dot_test_support::git();
    let real = Path::new(real.get_program());
    assert!(real.is_absolute());
    let log = fixture.home.join("calls");
    let shim = fixture.home.join("git");
    dot_test_support::install_fixture_executable(
        &shim,
        format!(
            "#!/bin/sh\nprintf 'call\\n' >>'{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        ),
        0o755,
    )
    .unwrap();
    let calls = |before: &str, after: &str| {
        std::fs::write(&log, "").unwrap();
        assert!(dot::init_client_identity::with_host_git(&shim, || {
            fixture.accepts(before, after)
        }));
        std::fs::read_to_string(&log).unwrap().lines().count()
    };
    let few = calls(&fixture.before, &fixture.after);
    assert!(few > 0, "the shim was not used");
    for index in 0..20 {
        stage(
            &fixture.repo,
            &format!("many/{index}/deep/er/file"),
            index.to_string().as_bytes(),
        );
    }
    let head = fixture.commit_all();
    assert_eq!(calls(&fixture.after, &head), few);
}

#[test]
fn updated_files_are_checked_in_a_sha256_repository() {
    let fixture = Fixture::with_format("normalize-sha256", "sha256");
    assert_eq!(fixture.after.len(), 64);
    assert!(fixture.accepts(&fixture.before, &fixture.after));
}

#[test]
fn a_directory_that_replaced_a_submodule_is_refused() {
    // What was below it before was never this repository's to judge.
    let fixture = Fixture::new("normalize-gitlink");
    let gitlink = format!("160000,{},module", fixture.before);
    git(
        &fixture.repo,
        &["update-index", "--add", "--cacheinfo", &gitlink],
    );
    let before = fixture.commit_index();
    git(&fixture.repo, &["rm", "-q", "--cached", "module"]);
    stage(&fixture.repo, "module/file", b"m\n");
    let after = fixture.commit_all();
    assert!(!fixture.accepts(&before, &after));
    // Not only because the list of changed files names the submodule.
    let root = fixture.repo.to_string_lossy();
    let dirs = UpdatedDirs::read(&fixture.prefix(), &before, &after).unwrap();
    assert!(!normalize_updated_path_parents(
        &root,
        &dirs,
        "module/file",
        "",
        mask()
    ));
}

#[test]
fn a_submodule_that_the_repository_hides_is_still_seen() {
    let fixture = Fixture::new("normalize-hidden-gitlink");
    let settings = "[submodule \"module\"]\n\tpath = module\n\turl = ./x\n\tignore = all\n";
    stage(&fixture.repo, ".gitmodules", settings.as_bytes());
    git(&fixture.repo, &["add", "-A"]);
    let gitlink = format!("160000,{},module", fixture.before);
    git(
        &fixture.repo,
        &["update-index", "--add", "--cacheinfo", &gitlink],
    );
    let before = fixture.commit_index();
    git(&fixture.repo, &["rm", "-q", "--cached", "module"]);
    stage(&fixture.repo, "module/file", b"m\n");
    let after = fixture.commit_all();
    // The folder of the submodule was missing when the snapshot was taken.
    let root = fixture.repo.to_string_lossy();
    assert!(!normalize_updated_paths(
        &fixture.prefix(),
        &root,
        "overlay",
        &before,
        &after,
        "",
        &fixture.home.to_string_lossy(),
        &[],
        mask(),
    ));
    let dirs = UpdatedDirs::read(&fixture.prefix(), &before, &after).unwrap();
    assert_eq!(dirs.before("module"), Some(DirBefore::Submodule));
}

#[test]
fn snapshot_parent_status_rejects_wrong_identity_and_malformed_rows() {
    for (snapshot, relative, identity, expected) in [
        ("1:2\tsub\n", "sub", "1:2", ParentStatus::Recorded),
        ("1:2\tsub\n", "other", "1:2", ParentStatus::Absent),
        ("1:2\tsub\n", "sub", "0:0", ParentStatus::Malformed),
        ("garbage\n", "sub", "1:2", ParentStatus::Malformed),
        ("1:2\tsub\textra\n", "sub", "1:2", ParentStatus::Malformed),
        ("1:2\tsub", "sub", "1:2", ParentStatus::Absent),
    ] {
        assert_eq!(
            snapshot_parent_status(snapshot, relative, identity),
            expected
        );
    }
}

#[test]
fn normalize_updated_path_parents_requires_plain_stable_commit_trees_and_clamps_new_dirs() {
    let fixture = Fixture::new("normalize-parents");
    let client = fixture.home.join("client");
    std::fs::create_dir_all(client.join("sub")).unwrap();
    std::fs::create_dir_all(client.join("newdir")).unwrap();
    std::fs::create_dir_all(client.join("stray")).unwrap();
    let root = client.to_string_lossy();
    let dirs = fixture.dirs();
    let snapshot =
        snapshot_updated_path_parents(&fixture.prefix(), &root, &fixture.before, &fixture.after)
            .unwrap();
    for (relative, expected) in [
        ("sub/new.txt", true),
        ("newdir/n.txt", true),
        ("top.txt", true),
        ("P/f.txt", false),
        // On disk, but not a directory that the pull changed.
        ("stray/f.txt", false),
    ] {
        assert_eq!(
            normalize_updated_path_parents(&root, &dirs, relative, &snapshot, mask()),
            expected,
            "{relative}"
        );
    }
    std::fs::remove_dir_all(client.join("sub")).unwrap();
    stage(&client, "sub", b"blocking\n");
    assert!(!normalize_updated_path_parents(
        &root,
        &dirs,
        "sub/new.txt",
        &snapshot,
        mask()
    ));
    std::fs::remove_file(client.join("sub")).unwrap();
    std::os::unix::fs::symlink("newdir", client.join("sub")).unwrap();
    assert!(!normalize_updated_path_parents(
        &root,
        &dirs,
        "sub/new.txt",
        &snapshot,
        mask()
    ));

    let no_newdir = snapshot
        .lines()
        .filter(|line| !line.ends_with("\tnewdir"))
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    std::fs::set_permissions(
        client.join("newdir"),
        std::fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    assert!(normalize_updated_path_parents(
        &root,
        &dirs,
        "newdir/n.txt",
        &no_newdir,
        mask()
    ));
    let ceiling = 0o777 & !(mask() & 0o777);
    assert_eq!(
        std::fs::metadata(client.join("newdir"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        ceiling
    );
}

#[test]
fn normalize_updated_path_stops_on_missing_content_mode_and_unsafe_path_failures() {
    let fixture = Fixture::new("normalize-path");
    let client = fixture.home.join("client");
    std::fs::create_dir_all(client.join("sub")).unwrap();
    stage(&client, "top.txt", b"a2\n");
    stage(&client, "sub/new.txt", b"n\n");
    let root = client.to_string_lossy();
    let dirs = fixture.dirs();
    let snapshot =
        snapshot_updated_path_parents(&fixture.prefix(), &root, &fixture.before, &fixture.after)
            .unwrap();
    let oid = blob(&fixture.repo, "top.txt");
    for (case, relative, mode, object, expected) in [
        (
            "symlink-mode",
            "sub/new.txt",
            "120000",
            "0000000000000000000000000000000000000000".into(),
            true,
        ),
        ("bad-mode", "top.txt", "100600", oid.clone(), false),
        (
            "content-mismatch",
            "top.txt",
            "100644",
            "0000000000000000000000000000000000000000".into(),
            false,
        ),
        ("clean-644", "top.txt", "100644", oid.clone(), true),
        ("clean-755", "top.txt", "100755", oid.clone(), true),
        ("missing", "gone.txt", "100644", oid.clone(), false),
        ("unsafe", "a/.GIT/b", "100644", oid.clone(), false),
    ] {
        assert_eq!(
            normalize_updated_path(
                &root,
                "base",
                relative,
                mode,
                &object,
                &dirs,
                &snapshot,
                &fixture.home.to_string_lossy(),
                &[],
                mask()
            ),
            expected,
            "{case}"
        );
    }
    // The content comes first: a file that is not the pulled one keeps its mode.
    let top = client.join("top.txt");
    std::fs::set_permissions(&top, std::fs::Permissions::from_mode(0o666)).unwrap();
    for (object, accepted, mode) in [("0".repeat(40), false, 0o666), (oid.clone(), true, 0o644)] {
        assert_eq!(
            normalize_updated_path(
                &root,
                "base",
                "top.txt",
                "100644",
                &object,
                &dirs,
                &snapshot,
                &fixture.home.to_string_lossy(),
                &[],
                0o022
            ),
            accepted
        );
        assert_eq!(
            std::fs::metadata(&top).unwrap().permissions().mode() & 0o777,
            mode
        );
    }
    let overlay = fixture.home.join("overlay");
    stage(&overlay, "home/owned.txt", b"owned\n");
    std::os::unix::fs::symlink(".dotfiles-o/home/owned.txt", fixture.home.join("owned.txt"))
        .unwrap();
    let record = format!("o|{}|https://example.invalid/x|git||git", overlay.display());
    assert!(normalize_updated_path(
        &root,
        "base",
        "owned.txt",
        "100644",
        "0000000000000000000000000000000000000000",
        &dirs,
        &snapshot,
        &fixture.home.to_string_lossy(),
        &[record],
        mask()
    ));
}

#[test]
fn normalize_updated_paths_accepts_clean_generation_and_rejects_worktree_or_index_changes() {
    let fixture = Fixture::new("normalize-all");
    let root = fixture.repo.to_string_lossy();
    let snapshot =
        snapshot_updated_path_parents(&fixture.prefix(), &root, &fixture.before, &fixture.after)
            .unwrap();
    let check = || {
        normalize_updated_paths(
            &fixture.prefix(),
            &root,
            "base",
            &fixture.before,
            &fixture.after,
            &snapshot,
            &fixture.home.to_string_lossy(),
            &[],
            mask(),
        )
    };
    assert!(check());
    std::fs::write(fixture.repo.join("sub/new.txt"), b"dirty\n").unwrap();
    assert!(!check());
    git(&fixture.repo, &["checkout", "-q", "--", "sub/new.txt"]);
    std::fs::write(fixture.repo.join("sub/new.txt"), b"staged\n").unwrap();
    git(&fixture.repo, &["add", "--", "sub/new.txt"]);
    assert!(!check());
}
