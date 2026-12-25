//! Native contracts for dirty detection, repair, and normalization.
use dot::repos_base::{Base, RepoKind, Topology};
use dot::repos_dirty;
use dot_test_support::TempDir;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
fn git(p: &Path, a: &[&str]) {
    assert!(
        dot_test_support::git()
            .arg("-C")
            .arg(p)
            .args(a)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    )
}
fn repo(tag: &str) -> TempDir {
    let d = TempDir::new(tag).unwrap();
    assert!(
        dot_test_support::git()
            .args(["init", "-q"])
            .arg(d.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(d.path().join("tracked"), b"v1\n").unwrap();
    git(d.path(), &["add", "tracked"]);
    git(
        d.path(),
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@e",
            "commit",
            "-qm",
            "seed",
        ],
    );
    d
}
fn prefix(p: &Path) -> Vec<OsString> {
    vec!["-C".into(), p.into()]
}
fn filetime_touch(path: &Path) {
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open for mtime")
        .set_modified(later)
        .expect("set mtime");
}
/// Give the upstream a new version of the file that the work tree has already,
/// uncommitted. Returns that version.
fn stage_listed_matching(work: &Path, upstream: &str) -> Vec<u8> {
    let branch = upstream.strip_prefix("origin/").expect("remote branch");
    let news = b"v2\n";
    std::fs::write(work.join("tracked"), news).unwrap();
    git(
        work,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@e",
            "commit",
            "-qam",
            "advance upstream",
        ],
    );
    git(work, &["push", "-q", "origin", &format!("HEAD:{branch}")]);
    git(work, &["reset", "-q", "HEAD~1"]);
    assert!(repos_dirty::is_worktree_dirty(Some(&prefix(work)), &[]));
    news.to_vec()
}
#[test]
fn dirty_matrix_covers_base_overlays_sync_and_missing() {
    let b = repo("dirty-base");
    let o = repo("dirty-overlay");
    let skipped = repo("dirty-skipped");
    std::fs::write(skipped.path().join("tracked"), b"ignored edit").unwrap();
    let records: Vec<String> = vec![];
    assert!(!repos_dirty::is_worktree_dirty(
        Some(&prefix(b.path())),
        &records
    ));
    std::fs::write(b.path().join("tracked"), b"base edit").unwrap();
    assert!(repos_dirty::is_worktree_dirty(
        Some(&prefix(b.path())),
        &records
    ));
    git(b.path(), &["checkout", "--", "tracked"]);
    std::fs::write(o.path().join("tracked"), b"overlay edit").unwrap();
    assert!(repos_dirty::is_worktree_dirty(
        Some(&prefix(b.path())),
        &[format!("o|{}||||git", o.path().display())]
    ));
    for records in [
        vec![format!("local|{}||||none", skipped.path().display())],
        vec!["missing|/missing||||git".into()],
        vec![format!("remainder|{}||||git|extra", o.path().display())],
    ] {
        assert!(!repos_dirty::is_worktree_dirty(
            Some(&prefix(b.path())),
            &records
        ));
    }
}
fn upstream(tag: &str) -> (TempDir, TempDir, PathBuf) {
    let remote = TempDir::new(&format!("{tag}-remote")).unwrap();
    assert!(
        dot_test_support::git()
            .args(["init", "--bare", "-q"])
            .arg(remote.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    let work = repo(&format!("{tag}-work"));
    git(
        work.path(),
        &["remote", "add", "origin", &remote.path().to_string_lossy()],
    );
    git(work.path(), &["push", "-qu", "origin", "HEAD"]);
    let branch = String::from_utf8(
        dot_test_support::git()
            .arg("-C")
            .arg(work.path())
            .args(["branch", "--show-current"])
            .stderr(std::process::Stdio::null())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    (
        remote,
        work,
        PathBuf::from(format!("origin/{}", branch.trim())),
    )
}
#[test]
fn configured_upstream_matrix() {
    let (_r, w, up) = upstream("dirty-upstream");
    assert_eq!(
        repos_dirty::configured_upstream(&prefix(w.path())).as_deref(),
        up.to_str()
    );
    let lonely = repo("dirty-lonely");
    assert_eq!(
        repos_dirty::configured_upstream(&prefix(lonely.path())),
        None
    );
    assert_eq!(
        repos_dirty::configured_upstream(&prefix(&lonely.path().join("missing"))),
        None
    );
    let home = TempDir::new("dirty-separate-home").unwrap();
    let git_dir = TempDir::new("dirty-separate-git").unwrap();
    assert!(
        dot_test_support::git()
            .args(["init", "--bare", "-q"])
            .arg(git_dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    let separate = Base {
        topology: Topology::Separate,
        client_git_dir: git_dir.path().to_string_lossy().into(),
        home: home.path().to_string_lossy().into(),
    };
    assert_eq!(
        repos_dirty::configured_upstream(&separate.git_prefix().unwrap()),
        None
    );
}
#[test]
fn dirty_files_match_ref_requires_dirty_equal_content_and_valid_ref() {
    let (_r, w, up) = upstream("dirty-ref");
    let p = prefix(w.path());
    assert!(
        !repos_dirty::dirty_files_match_ref(&w.path().to_string_lossy(), up.to_str().unwrap(), &p),
        "clean tree intentionally refuses"
    );
    let remote_bytes = stage_listed_matching(w.path(), up.to_str().unwrap());
    assert!(repos_dirty::dirty_files_match_ref(
        &w.path().to_string_lossy(),
        up.to_str().unwrap(),
        &p
    ));
    std::fs::write(w.path().join("tracked"), b"real edit\n").unwrap();
    assert!(!repos_dirty::dirty_files_match_ref(
        &w.path().to_string_lossy(),
        up.to_str().unwrap(),
        &p
    ));
    std::fs::write(w.path().join("tracked"), remote_bytes).unwrap();
    assert!(!repos_dirty::dirty_files_match_ref(
        &w.path().to_string_lossy(),
        "missing",
        &p
    ));
}
#[test]
fn dirty_files_match_remote_covers_missing_base_and_upstream() {
    let (_r, w, up) = upstream("dirty-remote");
    let p = prefix(w.path());
    assert!(!repos_dirty::dirty_files_match_remote(
        &w.path().to_string_lossy(),
        None
    ));
    let lonely = repo("dirty-remote-lonely");
    assert!(!repos_dirty::dirty_files_match_remote(
        &lonely.path().to_string_lossy(),
        Some(&prefix(lonely.path()))
    ));
    stage_listed_matching(w.path(), up.to_str().unwrap());
    assert!(repos_dirty::dirty_files_match_remote(
        &w.path().to_string_lossy(),
        Some(&p)
    ));
    std::fs::write(w.path().join("tracked"), b"real edit").unwrap();
    assert!(!repos_dirty::dirty_files_match_remote(
        &w.path().to_string_lossy(),
        Some(&p)
    ));
}
#[test]
fn try_resolve_dirty_restores_only_remote_matching_content() {
    let (_r, w, up) = upstream("dirty-resolve");
    stage_listed_matching(w.path(), up.to_str().unwrap());
    assert!(repos_dirty::try_resolve_dirty(
        &w.path().to_string_lossy(),
        Some(&prefix(w.path())),
        &[],
        &mut Vec::new()
    ));
    assert!(!repos_dirty::is_worktree_dirty(
        Some(&prefix(w.path())),
        &[]
    ));
    std::fs::write(w.path().join("tracked"), b"mine\n").unwrap();
    assert!(!repos_dirty::try_resolve_dirty(
        &w.path().to_string_lossy(),
        Some(&prefix(w.path())),
        &[],
        &mut Vec::new()
    ));
    assert_eq!(std::fs::read(w.path().join("tracked")).unwrap(), b"mine\n");
    assert!(up.to_str().unwrap().starts_with("origin/"));
    let plain = repo("dirty-resolve-plain");
    std::fs::write(plain.path().join("tracked"), b"mine\n").unwrap();
    assert!(!repos_dirty::try_resolve_dirty(
        &plain.path().to_string_lossy(),
        Some(&prefix(plain.path())),
        &[],
        &mut Vec::new()
    ));
    assert_eq!(
        std::fs::read(plain.path().join("tracked")).unwrap(),
        b"mine\n"
    );
    let (_clean_remote, clean, _) = upstream("dirty-resolve-clean");
    assert!(repos_dirty::try_resolve_dirty(
        &clean.path().to_string_lossy(),
        Some(&prefix(clean.path())),
        &[],
        &mut Vec::new()
    ));
    let (_overlay_remote, overlay, overlay_up) = upstream("dirty-resolve-overlay");
    stage_listed_matching(overlay.path(), overlay_up.to_str().unwrap());
    assert!(repos_dirty::try_resolve_dirty(
        "",
        None,
        &[format!("web|{}||||git", overlay.path().display())],
        &mut Vec::new()
    ));
    assert!(!repos_dirty::is_worktree_dirty(
        None,
        &[format!("web|{}||||git", overlay.path().display())]
    ));
}
#[test]
fn a_file_with_only_a_new_time_is_not_dirty() {
    let base = repo("dirty-touched-base");
    let overlay = repo("dirty-touched-overlay");
    let records = [format!("o|{}||||git", overlay.path().display())];
    let dirty = || repos_dirty::is_worktree_dirty(Some(&prefix(base.path())), &records);
    for work in [base.path(), overlay.path()] {
        filetime_touch(&work.join("tracked"));
        assert!(!dirty(), "{}", work.display());
    }
    // An edit beside it still counts, and only that is named.
    std::fs::write(overlay.path().join("second"), b"new\n").unwrap();
    git(overlay.path(), &["add", "second"]);
    filetime_touch(&overlay.path().join("tracked"));
    assert!(dirty());
    assert_eq!(
        repos_dirty::dirty_file_list(Some(&prefix(base.path())), &records),
        [format!("{}/second", overlay.path().display())]
    );
}

#[test]
fn a_touched_file_stays_dirty_while_the_index_is_locked() {
    let work = repo("dirty-touched-locked");
    filetime_touch(&work.path().join("tracked"));
    let lock = work.path().join(".git/index.lock");
    std::fs::write(&lock, b"").unwrap();
    assert!(repos_dirty::is_worktree_dirty(
        Some(&prefix(work.path())),
        &[]
    ));
    std::fs::remove_file(&lock).unwrap();
    assert!(!repos_dirty::is_worktree_dirty(
        Some(&prefix(work.path())),
        &[]
    ));
}

#[test]
fn checkout_dirty_files_restores_exact_tracked_paths_not_untracked() {
    let d = repo("dirty-checkout");
    std::fs::write(d.path().join("tracked"), b"changed\n").unwrap();
    std::fs::write(d.path().join("untracked"), b"keep\n").unwrap();
    repos_dirty::checkout_dirty_files(&prefix(d.path()));
    assert_eq!(std::fs::read(d.path().join("tracked")).unwrap(), b"v1\n");
    assert_eq!(
        std::fs::read(d.path().join("untracked")).unwrap(),
        b"keep\n"
    );
    repos_dirty::checkout_dirty_files(&prefix(&d.path().join("missing")));
}
#[test]
fn normalize_dirty_files_clears_stat_noise_but_preserves_content_edits() {
    let d = repo("dirty-normalize");
    filetime_touch(&d.path().join("tracked"));
    git(d.path(), &["update-index", "--refresh"]);
    repos_dirty::normalize_dirty_files(&prefix(d.path()));
    assert!(!repos_dirty::is_worktree_dirty(
        Some(&prefix(d.path())),
        &[]
    ));
    std::fs::write(d.path().join("tracked"), b"changed\n").unwrap();
    repos_dirty::normalize_repo(RepoKind::Base, "", Some(&prefix(d.path())));
    assert_eq!(
        std::fs::read(d.path().join("tracked")).unwrap(),
        b"changed\n"
    );
}
/// Normalize `d` and count how often Git looked for changed files.
fn normalize_counting(d: &TempDir) -> usize {
    let calls = d.path().join(".git/calls");
    let monitor = d.path().join(".git/monitor");
    // Git runs this program whenever it looks for changed files.
    dot_test_support::install_fixture_executable(
        &monitor,
        format!("#!/bin/sh\necho call >>'{}'\nexit 1\n", calls.display()),
        0o755,
    )
    .unwrap();
    git(
        d.path(),
        &["config", "core.fsmonitor", monitor.to_str().unwrap()],
    );
    // Otherwise Git tries both versions of the protocol.
    git(d.path(), &["config", "core.fsmonitorHookVersion", "1"]);
    repos_dirty::normalize_dirty_files(&prefix(d.path()));
    git(d.path(), &["config", "--unset", "core.fsmonitor"]);
    std::fs::read_to_string(&calls).unwrap().lines().count()
}
/// A repository with `count` committed files besides `tracked`.
fn repo_with_files(label: &str, count: usize) -> (TempDir, Vec<String>) {
    let d = repo(label);
    let files: Vec<String> = (0..count).map(|n| format!("file{n}")).collect();
    for file in &files {
        std::fs::write(d.path().join(file), b"v1\n").unwrap();
    }
    git(d.path(), &["add", "."]);
    (d, files)
}
#[test]
fn normalize_dirty_files_does_not_start_git_for_each_touched_file() {
    let (d, files) = repo_with_files("dirty-normalize-many", 30);
    for file in &files {
        filetime_touch(&d.path().join(file));
    }
    std::fs::write(d.path().join("file7"), b"changed\n").unwrap();

    let calls = normalize_counting(&d);

    assert!((1..files.len() / 2).contains(&calls), "{calls} calls");
    let changed = dot_test_support::git()
        .arg("-C")
        .arg(d.path())
        .args(["diff-files", "--name-only"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(changed.stdout).unwrap(), "file7\n");
    assert_eq!(std::fs::read(d.path().join("file7")).unwrap(), b"changed\n");
}
#[test]
fn normalize_dirty_files_lists_edited_files_only_once() {
    let (d, files) = repo_with_files("dirty-normalize-edits", 5);
    for file in &files {
        std::fs::write(d.path().join(file), b"changed\n").unwrap();
    }

    // One listing, and one check for each edit.
    assert_eq!(normalize_counting(&d), 1 + files.len());

    for file in &files {
        assert_eq!(std::fs::read(d.path().join(file)).unwrap(), b"changed\n");
    }
}
#[test]
fn normalize_dirty_files_keeps_an_edit_that_an_external_diff_tool_accepts() {
    let d = repo("dirty-normalize-external");
    git(d.path(), &["config", "diff.external", "true"]);
    git(d.path(), &["config", "diff.trustExitCode", "true"]);
    std::fs::write(d.path().join("tracked"), b"changed\n").unwrap();
    repos_dirty::normalize_dirty_files(&prefix(d.path()));
    assert_eq!(
        std::fs::read(d.path().join("tracked")).unwrap(),
        b"changed\n"
    );
}
#[test]
fn normalize_dirty_files_takes_a_name_for_no_pattern() {
    let d = repo("dirty-normalize-pattern");
    std::fs::write(d.path().join("track*"), b"v1\n").unwrap();
    git(d.path(), &["add", "track*"]);
    filetime_touch(&d.path().join("track*"));
    std::fs::write(d.path().join("tracked"), b"changed\n").unwrap();
    repos_dirty::normalize_dirty_files(&prefix(d.path()));
    assert_eq!(
        std::fs::read(d.path().join("tracked")).unwrap(),
        b"changed\n"
    );
}
#[test]
fn normalize_filtered_visits_base_and_git_overlays_only() {
    let b = repo("dirty-filter-base");
    let o = repo("dirty-filter-overlay");
    let local = repo("dirty-filter-local");
    std::fs::write(o.path().join("other"), b"v1\n").unwrap();
    git(o.path(), &["add", "other"]);
    git(
        o.path(),
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@e",
            "commit",
            "-qm",
            "add second file",
        ],
    );
    filetime_touch(&b.path().join("tracked"));
    filetime_touch(&o.path().join("tracked"));
    filetime_touch(&local.path().join("tracked"));
    std::fs::write(o.path().join("other"), b"real edit\n").unwrap();
    let records = vec![
        format!("o|{}||||git", o.path().display()),
        format!("local|{}||||none", local.path().display()),
        "missing|/missing||||git".into(),
    ];
    repos_dirty::normalize_filtered(Some(&prefix(b.path())), &records);
    assert!(!repos_dirty::is_worktree_dirty(
        Some(&prefix(b.path())),
        &[]
    ));
    assert_eq!(
        std::fs::read(o.path().join("other")).unwrap(),
        b"real edit\n"
    );
    let local_noise = dot_test_support::git()
        .arg("-C")
        .arg(local.path())
        .args(["diff-files", "--name-only"])
        .stderr(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(local_noise.stdout, b"tracked\n");
}
#[test]
fn dirty_file_list_names_base_files_and_prefixes_overlays() {
    let b = repo("dirty-list-base");
    let o = repo("dirty-list-overlay");
    assert!(repos_dirty::dirty_file_list(Some(&prefix(b.path())), &[]).is_empty());
    assert!(repos_dirty::dirty_file_list(None, &[]).is_empty());
    std::fs::write(b.path().join("tracked"), b"base edit").unwrap();
    assert_eq!(
        repos_dirty::dirty_file_list(Some(&prefix(b.path())), &[]),
        vec!["tracked".to_string()]
    );
    std::fs::write(o.path().join("tracked"), b"overlay edit").unwrap();
    let records = vec![format!("o|{}||||git", o.path().display())];
    assert_eq!(
        repos_dirty::dirty_file_list(Some(&prefix(b.path())), &records),
        vec![
            "tracked".to_string(),
            format!("{}/tracked", o.path().display()),
        ]
    );
    // Non-git overlays and missing worktrees contribute nothing.
    for records in [
        vec![format!("local|{}||||none", o.path().display())],
        vec!["missing|/missing||||git".to_string()],
    ] {
        assert_eq!(
            repos_dirty::dirty_file_list(None, &records),
            Vec::<String>::new(),
        );
    }
}
