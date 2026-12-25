//! Native integration tests for the single-overlay pull orchestrator.

use dot::log::Log;
use dot::progress_ui::Palette;
use dot::repos_base::{Base, Topology};
use dot::repos_overlays::DestinationInputs;
use dot::repos_pull_overlay::{
    PullOverlayInputs, PullOverlayOutcome, PullOverlayStatus, pull_overlay,
};
use dot::repos_pull_queries::CandidateEnv;
use dot_test_support::TempDir;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

fn git(repo: &Path, args: &[&str]) {
    let status = dot_test_support::git()
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} in {}", repo.display());
}

fn stage(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

fn commit(repo: &Path, message: &str) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", message]);
}

fn palette() -> Palette {
    Palette {
        reset: String::new(),
        bold: String::new(),
        dim: String::new(),
        green: String::new(),
        yellow: String::new(),
        red: String::new(),
        blue: String::new(),
        cyan: String::new(),
        white: String::new(),
    }
}

struct Fixture {
    _dir: TempDir,
    home: PathBuf,
    home_text: String,
    origin: PathBuf,
    origin_text: String,
    overlay: PathBuf,
    overlay_text: String,
}
impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = TempDir::new(tag).unwrap();
        let origin = dir.path().join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q"]);
        stage(&origin, "home/overlay.txt", b"v1\n");
        commit(&origin, "seed");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let overlay = home.join("overlay");
        let status = dot_test_support::git()
            .arg("clone")
            .arg("-q")
            .arg(&origin)
            .arg(&overlay)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        // `pull_overlay` runs git with the host's config; a repo-local
        // identity keeps its rebase commits working on
        // hosts (CI) with none configured.
        git(&overlay, &["config", "user.name", "t"]);
        git(&overlay, &["config", "user.email", "t@t"]);
        Self {
            home_text: home.to_string_lossy().into_owned(),
            origin_text: origin.to_string_lossy().into_owned(),
            overlay_text: overlay.to_string_lossy().into_owned(),
            _dir: dir,
            home,
            origin,
            overlay,
        }
    }

    fn pull(
        &self,
        url: &str,
        optional: bool,
        ui_total: Option<&str>,
        verbose: bool,
    ) -> (PullOverlayOutcome, Vec<u8>, Vec<u8>) {
        self.pull_with(url, optional, ui_total, verbose, false, &[])
    }

    /// [`Self::pull`] plus cron quiet mode and extra rebase arguments
    /// (for example `--exec` to stop the rebase without a conflict).
    fn pull_with(
        &self,
        url: &str,
        optional: bool,
        ui_total: Option<&str>,
        verbose: bool,
        quiet: bool,
        extra: &[&str],
    ) -> (PullOverlayOutcome, Vec<u8>, Vec<u8>) {
        let dest = DestinationInputs {
            pwd: self.home_text.clone(),
            home: self.home_text.clone(),
            xdg_state_home: None,
            install_dir: None,
            state_dir: None,
            overlay_paths: vec![],
            init_backup: None,
        };
        let candidate = CandidateEnv {
            home: self.home_text.clone(),
            checkout: format!("{}/.local/share/cgraf78/dot", self.home_text),
            pwd: self.home_text.clone(),
            source_root: env!("CARGO_MANIFEST_DIR").to_string(),
            state_home: format!("{}/.local/state", self.home_text),
            install_root: format!("{}/.local/share", self.home_text),
            provider_state: format!("{}/.local/state/shdeps", self.home_text),
            overlay_paths: vec![],
            init_backup: None,
            config_file: None,
        };
        let base = Base {
            topology: Topology::Ordinary,
            client_git_dir: String::new(),
            home: self.home_text.clone(),
        };
        let logger = Log::new(false, false);
        let colors = palette();
        let mut moves = dot::temp::MoveCache::default();
        let tool = moves.tool().unwrap();
        let mut out = vec![];
        let mut warnings = vec![];
        let extra: Vec<OsString> = extra.iter().map(OsString::from).collect();
        let outcome = pull_overlay(
            &PullOverlayInputs {
                name: "work",
                path: &self.overlay_text,
                url,
                optional,
                extra_args: &extra,
                home: &self.home_text,
                ui_total,
                dot_quiet: Some(if quiet { "1" } else { "0" }),
                dot_verbose: Some(if verbose { "1" } else { "0" }),
                palette: &colors,
                live_active: false,
                multibyte: false,
                candidate: &candidate,
                base: &base,
                quarantine: None,
                overlays: &[],
                dest: &dest,
                manifest: &format!("{}/manifest", self.home_text),
                legacy_manifest: &format!("{}/legacy", self.home_text),
                euid: dot::temp::current_uid().unwrap(),
                source_root: Path::new(env!("CARGO_MANIFEST_DIR")),
                tmp: &self.home,
                tool: &tool,
                log: &logger,
                prefetch: None,
            },
            &mut moves,
            &mut out,
            &mut warnings,
        );
        (outcome, out, warnings)
    }
}

#[test]
fn missing_checkout_is_cloned_and_invalid_clone_is_cleaned_up() {
    let valid = Fixture::new("overlay-clone");
    std::fs::remove_dir_all(&valid.overlay).unwrap();
    let (outcome, _, warnings) = valid.pull(&valid.origin_text, false, None, false);
    assert_eq!(outcome.status, PullOverlayStatus::Cloned);
    assert_eq!(outcome.rc, 0);
    assert!(warnings.is_empty());
    assert_eq!(
        std::fs::read(valid.overlay.join("home/overlay.txt")).unwrap(),
        b"v1\n"
    );

    let bad = Fixture::new("overlay-bad-clone");
    std::fs::remove_dir_all(&bad.overlay).unwrap();
    let missing = bad
        ._dir
        .path()
        .join("missing")
        .to_string_lossy()
        .into_owned();
    let (outcome, _, warnings) = bad.pull(&missing, false, None, false);
    assert_eq!(outcome.status, PullOverlayStatus::Failed);
    assert!(!bad.overlay.exists());
    assert!(
        String::from_utf8(warnings)
            .unwrap()
            .contains("clone failed")
    );

    let optional = Fixture::new("overlay-optional-clone");
    std::fs::remove_dir_all(&optional.overlay).unwrap();
    assert_eq!(
        optional.pull(&missing, true, None, false).0.status,
        PullOverlayStatus::Empty
    );
}

#[test]
fn existing_non_worktree_and_wrong_origin_are_left_untouched() {
    let plain = Fixture::new("overlay-plain");
    std::fs::remove_dir_all(&plain.overlay).unwrap();
    stage(&plain.overlay, "user.txt", b"user\n");
    let (outcome, _, warnings) = plain.pull(&plain.origin_text, false, None, false);
    assert_eq!(outcome.status, PullOverlayStatus::Failed);
    assert_eq!(
        std::fs::read(plain.overlay.join("user.txt")).unwrap(),
        b"user\n"
    );
    assert!(
        String::from_utf8(warnings)
            .unwrap()
            .contains("not a Git worktree")
    );

    let mismatch = Fixture::new("overlay-origin");
    git(
        &mismatch.overlay,
        &["remote", "set-url", "origin", "/elsewhere"],
    );
    let (outcome, _, _) = mismatch.pull(&mismatch.origin_text, false, None, false);
    assert_eq!(outcome.status, PullOverlayStatus::Failed);
    assert_eq!(
        std::fs::read(mismatch.overlay.join("home/overlay.txt")).unwrap(),
        b"v1\n"
    );
}

#[test]
fn upstream_states_are_classified_and_updates_are_installed() {
    let skipped = Fixture::new("overlay-skipped");
    git(&skipped.overlay, &["branch", "--unset-upstream"]);
    assert_eq!(
        skipped
            .pull(&skipped.origin_text, false, None, false)
            .0
            .status,
        PullOverlayStatus::Skipped
    );

    let current = Fixture::new("overlay-current");
    assert_eq!(
        current
            .pull(&current.origin_text, false, None, false)
            .0
            .status,
        PullOverlayStatus::Current
    );

    let changed = Fixture::new("overlay-changed");
    stage(&changed.origin, "home/new.txt", b"new\n");
    commit(&changed.origin, "update");
    let (outcome, _, warnings) = changed.pull(&changed.origin_text, false, None, false);
    assert_eq!(outcome.status, PullOverlayStatus::Changed);
    assert!(warnings.is_empty());
    assert_eq!(
        std::fs::read(changed.overlay.join("home/new.txt")).unwrap(),
        b"new\n"
    );
}

#[test]
fn invalid_candidates_and_diverged_updates_fail_without_installing_them() {
    let invalid = Fixture::new("overlay-invalid");
    stage(&invalid.origin, "home/.dotfiles/evil", b"bad\n");
    commit(&invalid.origin, "invalid");
    let (outcome, _, warnings) = invalid.pull(&invalid.origin_text, false, None, false);
    assert_eq!(outcome.status, PullOverlayStatus::Failed);
    assert!(!invalid.overlay.join("home/.dotfiles/evil").exists());
    assert!(
        String::from_utf8(warnings)
            .unwrap()
            .contains("reserved-path validation")
    );

    let diverged = Fixture::new("overlay-diverged");
    stage(&diverged.overlay, "home/overlay.txt", b"local\n");
    commit(&diverged.overlay, "local");
    stage(&diverged.origin, "home/overlay.txt", b"remote\n");
    commit(&diverged.origin, "remote");
    let outcome = diverged.pull(&diverged.origin_text, false, None, false).0;
    assert_eq!(outcome.status, PullOverlayStatus::Failed);
    // The failed rebase is aborted: no conflict markers in the live
    // file, and HEAD back on its branch.
    assert_eq!(
        std::fs::read(diverged.overlay.join("home/overlay.txt")).unwrap(),
        b"local\n"
    );
    assert!(!rebase_in_progress(&diverged.overlay));
    assert_eq!(
        git_status(&diverged.overlay, &["symbolic-ref", "-q", "HEAD"]),
        Some(0)
    );
    assert_rebase_aborted(&diverged.overlay);
}

/// Exit status of a raw git query in `repo` (hermetic config).
fn git_status(repo: &Path, args: &[&str]) -> Option<i32> {
    dot_test_support::git()
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .code()
}

/// Proof that a rebase really started and was aborted (identical bytes
/// alone could also mean the rebase never started).
fn assert_rebase_aborted(repo: &Path) {
    let output = |args: &[&str]| {
        let output = dot_test_support::git()
            .arg("-C")
            .arg(repo)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let reflog = output(&["reflog", "-n", "5", "--format=%gs"]);
    assert!(reflog.contains("rebase (abort)"), "{reflog}");
    assert_eq!(output(&["stash", "list"]), "");
}

/// Whether `repo` has a rebase in progress (either backend).
fn rebase_in_progress(repo: &Path) -> bool {
    repo.join(".git/rebase-merge").exists() || repo.join(".git/rebase-apply").exists()
}

#[test]
fn a_recorded_conflict_is_not_replayed_until_a_side_moves() {
    let diverged = Fixture::new("overlay-repeat-conflict");
    stage(&diverged.overlay, "home/overlay.txt", b"local\n");
    commit(&diverged.overlay, "local");
    stage(&diverged.origin, "home/overlay.txt", b"remote\n");
    commit(&diverged.origin, "remote");
    let first = diverged.pull(&diverged.origin_text, false, None, false).0;
    assert_eq!(first.status, PullOverlayStatus::Failed);
    assert_eq!(
        first.reason.expect("reason").text,
        "CONFLICT (content): Merge conflict in home/overlay.txt"
    );
    let aborts = || {
        let output = dot_test_support::git()
            .arg("-C")
            .arg(&diverged.overlay)
            .args(["reflog", "--format=%gs"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.starts_with("rebase (abort)"))
            .count()
    };
    assert_eq!(aborts(), 1);
    // Loud and optional repeats both leave the work tree alone.
    let (outcome, _, warnings) = diverged.pull(&diverged.origin_text, false, None, false);
    assert_eq!(outcome.status, PullOverlayStatus::Failed);
    assert!(
        String::from_utf8_lossy(&warnings).contains("failed to rebase onto its upstream"),
        "{}",
        String::from_utf8_lossy(&warnings)
    );
    assert_eq!(
        diverged
            .pull(&diverged.origin_text, true, None, false)
            .0
            .status,
        PullOverlayStatus::Empty
    );
    assert_eq!(aborts(), 1);
    stage(&diverged.origin, "home/later.txt", b"later\n");
    commit(&diverged.origin, "later");
    assert_eq!(
        diverged
            .pull(&diverged.origin_text, false, None, false)
            .0
            .status,
        PullOverlayStatus::Failed
    );
    assert_eq!(aborts(), 2);
}

#[test]
fn optional_overlay_failed_rebase_is_aborted() {
    // The optional pull stays quiet and statusless on failure, but it
    // must still not strand the checkout mid-rebase.
    let diverged = Fixture::new("overlay-optional-diverged");
    stage(&diverged.overlay, "home/overlay.txt", b"local\n");
    commit(&diverged.overlay, "local");
    stage(&diverged.origin, "home/overlay.txt", b"remote\n");
    commit(&diverged.origin, "remote");
    let outcome = diverged.pull(&diverged.origin_text, true, None, false).0;
    assert_eq!(outcome.status, PullOverlayStatus::Empty);
    assert!(!rebase_in_progress(&diverged.overlay));
    assert_rebase_aborted(&diverged.overlay);
    assert_eq!(
        std::fs::read(diverged.overlay.join("home/overlay.txt")).unwrap(),
        b"local\n"
    );
}

#[test]
fn an_overlay_whose_upstream_cannot_be_read_is_skipped_and_named() {
    type Loss = fn(&Fixture);
    let cases: [(&str, Loss, &str); 3] = [
        (
            "pruned",
            |lost| {
                let remotes = lost.overlay.join(".git/refs/remotes");
                std::fs::remove_dir_all(remotes).expect("remote copies");
                let packed = lost.overlay.join(".git/packed-refs");
                let _ = std::fs::remove_file(packed);
            },
            "is gone here; run 'git -C ",
        ),
        (
            "no remote",
            |lost| {
                let branch = branch(&lost.overlay);
                let key = format!("branch.{branch}.remote");
                git(&lost.overlay, &["config", "--unset", &key]);
            },
            "Git cannot follow its upstream setting; set another: 'git -C ",
        ),
        (
            "a pull request",
            |lost| {
                let branch = branch(&lost.overlay);
                let key = format!("branch.{branch}.merge");
                git(&lost.overlay, &["config", &key, "refs/pull/7/head"]);
            },
            "Git cannot follow its upstream setting; set another: 'git -C ",
        ),
    ];
    for (label, lose, advice) in cases {
        for optional in [false, true] {
            let lost = Fixture::new("overlay-lost-upstream");
            lose(&lost);
            let (outcome, _, warnings) = lost.pull(&lost.origin_text, optional, None, false);
            let warnings = String::from_utf8_lossy(&warnings);
            assert_eq!(
                outcome.status,
                PullOverlayStatus::LostUpstream,
                "{label}, optional={optional}: {warnings}"
            );
            assert!(warnings.contains("overlay gets no updates: "), "{warnings}");
            assert!(warnings.contains(advice), "{label}: {warnings}");
        }
    }
}

/// The branch that `repo` is on.
fn branch(repo: &Path) -> String {
    let output = dot_test_support::git()
        .arg("-C")
        .arg(repo)
        .args(["symbolic-ref", "--short", "HEAD"])
        .output()
        .expect("git");
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .trim()
        .to_string()
}

#[test]
fn user_rebase_and_detached_head_warn_and_skip_without_failing() {
    // A rebase dot did not start is the user's work in progress: it
    // warns and skips, optional or not, never fails the update, and
    // never suggests aborting it. A bare detached HEAD does the same.
    for optional in [false, true] {
        let stranded = Fixture::new("overlay-stranded");
        stage(&stranded.overlay, "home/overlay.txt", b"local\n");
        commit(&stranded.overlay, "local");
        stage(&stranded.origin, "home/overlay.txt", b"remote\n");
        commit(&stranded.origin, "remote");
        git(&stranded.overlay, &["fetch", "-q", "origin"]);
        assert_eq!(
            git_status(&stranded.overlay, &["rebase", "origin/HEAD"]),
            Some(1)
        );
        let (outcome, _, warnings) = stranded.pull(&stranded.origin_text, optional, None, false);
        let warnings = String::from_utf8_lossy(&warnings);
        assert_eq!(
            outcome.status,
            PullOverlayStatus::Skipped,
            "optional={optional}: {warnings}"
        );
        assert!(warnings.contains("dot did not start"), "{warnings}");
        assert!(!warnings.contains("--abort"), "{warnings}");
        assert!(rebase_in_progress(&stranded.overlay));

        let detached = Fixture::new("overlay-detached");
        git(&detached.overlay, &["checkout", "-q", "--detach"]);
        let (outcome, _, warnings) = detached.pull(&detached.origin_text, optional, None, false);
        assert_eq!(
            outcome.status,
            PullOverlayStatus::Skipped,
            "optional={optional}"
        );
        assert!(
            String::from_utf8_lossy(&warnings).contains("detached"),
            "{}",
            String::from_utf8_lossy(&warnings)
        );
    }
}

/// Seed `fixture` with a local commit and an upstream commit that
/// touch different files, so a rebase replays cleanly unless
/// something other than a conflict stops it.
fn diverge_cleanly(fixture: &Fixture) {
    stage(&fixture.overlay, "home/local.txt", b"local\n");
    commit(&fixture.overlay, "local");
    stage(&fixture.origin, "home/new.txt", b"new\n");
    commit(&fixture.origin, "update");
}

/// Number of `rebase (abort)` entries in the overlay's HEAD reflog.
fn abort_count(repo: &Path) -> usize {
    let output = dot_test_support::git()
        .arg("-C")
        .arg(repo)
        .args(["reflog", "--format=%gs"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with("rebase (abort)"))
        .count()
}

#[test]
fn commit_hooks_do_not_stop_the_replay_of_local_commits() {
    for optional in [false, true] {
        let fixture = Fixture::new("overlay-hooks");
        diverge_cleanly(&fixture);
        let hooks = fixture.overlay.join(".git/gate-hooks");
        std::fs::create_dir(&hooks).unwrap();
        let hook = hooks.join("prepare-commit-msg");
        dot_test_support::install_fixture_executable(&hook, "#!/bin/sh\nexit 1\n", 0o755).unwrap();
        git(
            &fixture.overlay,
            &["config", "core.hooksPath", &hooks.to_string_lossy()],
        );
        let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, optional, None, false);
        assert_eq!(
            outcome.status,
            PullOverlayStatus::Changed,
            "optional={optional}: {}",
            String::from_utf8_lossy(&warnings)
        );
    }
}

#[test]
fn a_rebase_that_failed_without_conflicts_is_retried_once_then_not_replayed() {
    let fixture = Fixture::new("overlay-exec-failure");
    diverge_cleanly(&fixture);
    let exec = ["--exec", "false"];
    let run = |optional| {
        fixture
            .pull_with(&fixture.origin_text, optional, None, false, false, &exec)
            .clone_parts()
    };
    assert_eq!(run(false).0, PullOverlayStatus::Failed);
    assert_eq!(abort_count(&fixture.overlay), 1);
    // The optional pull takes the one retry quietly.
    assert_eq!(run(true).0, PullOverlayStatus::Empty);
    assert_eq!(abort_count(&fixture.overlay), 2);
    let (status, warnings) = run(false);
    assert_eq!(status, PullOverlayStatus::Failed);
    assert!(
        warnings.contains(&format!("git -C {} pull --rebase", fixture.overlay_text)),
        "{warnings}"
    );
    assert_eq!(run(true).0, PullOverlayStatus::Empty);
    assert_eq!(abort_count(&fixture.overlay), 2);
}

/// Start a rebase in the overlay that stops mid-way (an `--exec`
/// that fails after the first pick) and record it the way dot
/// records its own rebase before running it.
fn strand_dot_rebase(fixture: &Fixture, exec: &str) {
    git(&fixture.overlay, &["fetch", "-q", "origin"]);
    let rev = |spec: &str| {
        let output = dot_test_support::git()
            .arg("-C")
            .arg(&fixture.overlay)
            .args(["rev-parse", spec])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    std::fs::write(
        fixture.overlay.join(".git/dot-rebase-inflight"),
        format!("{} {}\n", rev("HEAD"), rev("origin/HEAD^{commit}")),
    )
    .unwrap();
    assert_eq!(
        git_status(&fixture.overlay, &["rebase", "--exec", exec, "origin/HEAD"]),
        Some(1)
    );
    assert!(rebase_in_progress(&fixture.overlay));
}

#[test]
fn its_own_interrupted_rebase_is_healed_and_pulled() {
    for optional in [false, true] {
        let fixture = Fixture::new("overlay-heal");
        diverge_cleanly(&fixture);
        strand_dot_rebase(&fixture, "false");
        let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, optional, None, false);
        let warnings = String::from_utf8_lossy(&warnings);
        assert_eq!(
            outcome.status,
            PullOverlayStatus::Changed,
            "optional={optional}: {warnings}"
        );
        assert!(warnings.contains("interrupted"), "{warnings}");
        assert_eq!(abort_count(&fixture.overlay), 1);
        assert!(!rebase_in_progress(&fixture.overlay));
        assert_eq!(
            std::fs::read(fixture.overlay.join("home/new.txt")).unwrap(),
            b"new\n"
        );
    }
}

#[test]
fn a_failed_abort_is_surfaced_even_for_optional_overlays() {
    // The optional pull stays quiet about ordinary failures, but a
    // rebase of its own that `--abort` cannot undo (here a stale
    // index lock) leaves mid-rebase files live: it warns with the
    // exact command for this checkout and fails, both on the run
    // itself and when a later run finds its interrupted rebase.
    // Each scenario is a fresh fixture: the in-process upstream probe
    // cache would otherwise serve the first run's answer.
    let lock = "touch .git/index.lock; false";
    for optional in [false, true] {
        let fixture = Fixture::new("overlay-abort-fails");
        diverge_cleanly(&fixture);
        let hint = format!("git -C {} rebase --abort", fixture.overlay_text);
        let (outcome, _, warnings) = fixture.pull_with(
            &fixture.origin_text,
            optional,
            None,
            false,
            false,
            &["--exec", lock],
        );
        let warnings = String::from_utf8_lossy(&warnings);
        assert_eq!(
            outcome.status,
            PullOverlayStatus::Failed,
            "optional={optional}: {warnings}"
        );
        assert!(warnings.contains(&hint), "{warnings}");
        assert!(rebase_in_progress(&fixture.overlay));
        // The record the pull wrote before rebasing names exactly the
        // state git left, so the next run can claim it.
        let state = |leaf: &str| {
            std::fs::read_to_string(fixture.overlay.join(".git/rebase-merge").join(leaf))
                .unwrap()
                .trim()
                .to_string()
        };
        assert_eq!(
            std::fs::read_to_string(fixture.overlay.join(".git/dot-rebase-inflight")).unwrap(),
            format!("{} {}\n", state("orig-head"), state("onto"))
        );

        let stranded = Fixture::new("overlay-heal-fails");
        diverge_cleanly(&stranded);
        strand_dot_rebase(&stranded, lock);
        let hint = format!("git -C {} rebase --abort", stranded.overlay_text);
        let (outcome, _, warnings) = stranded.pull(&stranded.origin_text, optional, None, false);
        let warnings = String::from_utf8_lossy(&warnings);
        assert_eq!(
            outcome.status,
            PullOverlayStatus::Failed,
            "optional={optional}: {warnings}"
        );
        assert!(warnings.contains(&hint), "{warnings}");
        assert!(rebase_in_progress(&stranded.overlay));
    }
}

/// Every file of a work tree, with its permissions and content.
#[cfg(unix)]
type Files = std::collections::BTreeMap<String, (u32, String)>;

#[cfg(unix)]
fn files(root: &Path) -> Files {
    use std::os::unix::fs::PermissionsExt as _;

    let mut found = Files::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let mode = path.metadata().unwrap().permissions().mode() & 0o777;
            let name = path.strip_prefix(root).unwrap().to_string_lossy();
            let text = std::fs::read_to_string(&path).unwrap();
            found.insert(name.into_owned(), (mode, text));
        }
    }
    found
}

/// What someone does to a work tree that has `home/overlay.txt`.
#[cfg(unix)]
type Change = fn(&Path);

/// Pull an overlay whose user made `edit` while its origin got `news`: the
/// status, the warnings, and the files before and after.
#[cfg(unix)]
fn pull_edited(
    optional: bool,
    news: Change,
    edit: Change,
) -> (PullOverlayStatus, String, Files, Files) {
    let fixture = Fixture::new("overlay-edited");
    news(&fixture.origin);
    git(&fixture.origin, &["add", "-A"]);
    commit(&fixture.origin, "news");
    edit(&fixture.overlay);
    let before = files(&fixture.overlay);
    let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, optional, None, false);
    assert_eq!(git_text(&fixture.overlay, &["stash", "list"]), "");
    assert_only_work_tree(&fixture.overlay);
    (
        outcome.status,
        String::from_utf8(warnings).unwrap(),
        before,
        files(&fixture.overlay),
    )
}

fn git_text(repo: &Path, args: &[&str]) -> String {
    let output = dot_test_support::git()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Nothing is left of the work tree in which commits are replayed.
#[cfg(unix)]
fn assert_only_work_tree(repo: &Path) {
    assert_eq!(git_text(repo, &["worktree", "list"]).lines().count(), 1);
    assert!(!repo.join(".git/dot-replay").exists());
}

#[cfg(unix)]
fn put(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[cfg(unix)]
fn put_staged(root: &Path, file: &str, text: &str) {
    put(root, file, text);
    git(root, &["add", file]);
}

#[cfg(unix)]
fn set_mode(root: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    let path = root.join("home/overlay.txt");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[test]
fn a_pull_leaves_everything_alone_if_it_would_change_an_edited_file() {
    let write: Change = |root| put(root, "home/overlay.txt", "news\n");
    let other: Change = |root| put(root, "home/other.txt", "news\n");
    let mine: Change = |root| put(root, "home/overlay.txt", "mine\n");
    // The last column is a file that the warning has to name.
    let cases: [(&str, Change, Change, &str); 20] = [
        ("edited", write, mine, "home/overlay.txt"),
        (
            "edited and staged",
            write,
            |root| put_staged(root, "home/overlay.txt", "mine\n"),
            "home/overlay.txt",
        ),
        (
            "staged, then put back",
            write,
            |root| {
                put_staged(root, "home/overlay.txt", "mine\n");
                put(root, "home/overlay.txt", "v1\n");
            },
            "home/overlay.txt",
        ),
        (
            "edited at another place",
            |root| put(root, "home/overlay.txt", "news\nv1\n"),
            |root| put(root, "home/overlay.txt", "v1\n\n\n\nmine\n"),
            "home/overlay.txt",
        ),
        (
            "made executable",
            write,
            |root| set_mode(root, 0o755),
            "home/overlay.txt",
        ),
        (
            "deleted",
            write,
            |root| std::fs::remove_file(root.join("home/overlay.txt")).unwrap(),
            "home/overlay.txt",
        ),
        (
            "edited, deleted upstream",
            |root| std::fs::remove_file(root.join("home/overlay.txt")).unwrap(),
            mine,
            "home/overlay.txt",
        ),
        (
            "taken out of the index",
            write,
            |root| git(root, &["rm", "-q", "--cached", "home/overlay.txt"]),
            "home/overlay.txt",
        ),
        (
            "taken out of the index, deleted upstream",
            |root| std::fs::remove_file(root.join("home/overlay.txt")).unwrap(),
            |root| git(root, &["rm", "-q", "--cached", "home/overlay.txt"]),
            "home/overlay.txt",
        ),
        (
            "a new file where the upstream has a directory",
            |root| put(root, "home/new/file", "news\n"),
            |root| put_staged(root, "home/new", "mine\n"),
            "home/new",
        ),
        (
            "a new directory where the upstream has a file",
            |root| put(root, "home/new", "news\n"),
            |root| put_staged(root, "home/new/file", "mine\n"),
            "home/new/file",
        ),
        (
            "a new file, staged and deleted, that the upstream adds",
            |root| put(root, "home/new", "news\n"),
            |root| {
                put_staged(root, "home/new", "mine\n");
                std::fs::remove_file(root.join("home/new")).unwrap();
            },
            "home/new",
        ),
        (
            "a file for a directory that gets a new file",
            other,
            |root| {
                std::fs::remove_dir_all(root.join("home")).unwrap();
                put(root, "home", "mine\n");
            },
            "home/overlay.txt",
        ),
        (
            "a link for a directory that gets a new file",
            other,
            |root| {
                std::fs::rename(root.join("home"), root.join("elsewhere")).unwrap();
                std::os::unix::fs::symlink("elsewhere", root.join("home")).unwrap();
            },
            "home/overlay.txt",
        ),
        (
            "edited, with a commit that does not apply",
            write,
            |root| {
                put_staged(root, "home/overlay.txt", "committed\n");
                put_staged(root, "home/mine.txt", "v1\n");
                commit(root, "mine");
                put(root, "home/mine.txt", "mine\n");
            },
            "home/mine.txt",
        ),
        (
            "edited, with a merge that changes something itself",
            write,
            |root| {
                put_staged(root, "home/mine.txt", "v1\n");
                commit(root, "mine");
                git(root, &["checkout", "-q", "-b", "side", "HEAD~1"]);
                put_staged(root, "home/side.txt", "side\n");
                commit(root, "side");
                git(root, &["checkout", "-q", "-"]);
                git(root, &["merge", "-q", "--no-commit", "side"]);
                put_staged(root, "home/merged.txt", "only here\n");
                commit(root, "merge");
                put(root, "home/mine.txt", "mine\n");
            },
            "home/mine.txt",
        ),
        (
            "edited, with a merge that a rebase would undo",
            write,
            |root| {
                put_staged(root, "home/mine.txt", "v1\n");
                put_staged(root, "home/line.txt", "1\n");
                commit(root, "mine");
                git(root, &["checkout", "-q", "-b", "side"]);
                for text in ["2\n", "1\n"] {
                    put_staged(root, "home/line.txt", text);
                    commit(root, "side");
                }
                git(root, &["checkout", "-q", "-"]);
                put_staged(root, "home/line.txt", "2\n");
                commit(root, "line");
                git(root, &["merge", "-q", "--no-edit", "side"]);
                put(root, "home/mine.txt", "mine\n");
            },
            "home/mine.txt",
        ),
        (
            "the news is there already, but something else is staged",
            write,
            |root| {
                put_staged(root, "home/overlay.txt", "staged\n");
                put(root, "home/overlay.txt", "news\n");
            },
            "home/overlay.txt",
        ),
        (
            "edited, with a commit beside it",
            write,
            |root| {
                put_staged(root, "home/mine.txt", "mine\n");
                commit(root, "mine");
                put(root, "home/overlay.txt", "mine\n");
            },
            "home/overlay.txt",
        ),
        (
            "edited after a commit renamed it",
            write,
            |root| {
                git(root, &["mv", "home/overlay.txt", "home/renamed.txt"]);
                commit(root, "rename");
                put(root, "home/renamed.txt", "mine\n");
            },
            "home/renamed.txt",
        ),
    ];
    for (label, news, edit, named) in cases {
        // An optional overlay has its own way through the same steps.
        let kinds: &[bool] = if label == "edited" {
            &[false, true]
        } else {
            &[false]
        };
        for &optional in kinds {
            let (status, warnings, before, after) = pull_edited(optional, news, edit);
            assert_eq!(after, before, "{label}: {warnings}");
            assert_eq!(status, PullOverlayStatus::LocalEdits, "{label}: {warnings}");
            assert!(
                warnings.contains("work overlay is not updated, because ")
                    && warnings.contains(&format!(" edits: {named}; ")),
                "{label}: {warnings}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn a_pull_goes_on_beside_edits_that_it_does_not_change() {
    let write: Change = |root| put(root, "home/overlay.txt", "news\n");
    let other: Change = |root| put(root, "home/other.txt", "news\n");
    let delete: Change = |root| std::fs::remove_file(root.join("home/overlay.txt")).unwrap();
    let cases: [(&str, Change, Change); 11] = [
        ("edited", other, |root| {
            put(root, "home/overlay.txt", "mine\n")
        }),
        ("edited and private", other, |root| {
            put(root, "home/overlay.txt", "mine\n");
            set_mode(root, 0o600);
        }),
        ("staged", other, |root| {
            put_staged(root, "home/overlay.txt", "mine\n")
        }),
        ("deleted", other, delete),
        ("new, staged and deleted", other, |root| {
            put_staged(root, "home/new", "mine\n");
            std::fs::remove_file(root.join("home/new")).unwrap();
        }),
        (
            "edited, with a strategy for the user's own merges",
            other,
            |root| {
                put(root, "home/overlay.txt", "mine\n");
                git(root, &["config", "pull.twohead", "ours"]);
                for branch in ["main", "master"] {
                    let name = format!("branch.{branch}.mergeOptions");
                    git(root, &["config", &name, "-s ours"]);
                }
            },
        ),
        (
            "edited, with settings for the user's own merges",
            other,
            |root| {
                put(root, "home/overlay.txt", "mine\n");
                git(root, &["config", "merge.verifySignatures", "true"]);
                git(root, &["config", "merge.autoStash", "true"]);
                for branch in ["main", "master"] {
                    git(
                        root,
                        &[
                            "config",
                            &format!("branch.{branch}.mergeOptions"),
                            "--squash",
                        ],
                    );
                }
            },
        ),
        (
            "deleted on both sides",
            |root| {
                std::fs::remove_file(root.join("home/overlay.txt")).unwrap();
                put(root, "home/other.txt", "news\n");
            },
            delete,
        ),
        ("taken out of the index", other, |root| {
            git(root, &["rm", "-q", "--cached", "home/overlay.txt"]);
        }),
        (
            "its directory replaced by a file",
            |root| put(root, "other.txt", "news\n"),
            |root| {
                std::fs::remove_dir_all(root.join("home")).unwrap();
                put(root, "home", "mine\n");
            },
        ),
        (
            "the news is there already",
            |root| {
                put(root, "home/overlay.txt", "news\n");
                put(root, "home/other.txt", "news\n");
            },
            write,
        ),
    ];
    for (label, news, edit) in cases {
        let (status, warnings, before, mut after) = pull_edited(false, news, edit);
        assert_eq!(status, PullOverlayStatus::Changed, "{label}: {warnings}");
        let arrived = after
            .remove("home/other.txt")
            .or_else(|| after.remove("other.txt"));
        assert_eq!(
            arrived.map(|file| file.1).as_deref(),
            Some("news\n"),
            "{label}"
        );
        assert_eq!(after, before, "{label}: {warnings}");
    }
}

/// What an overlay looks like after a pull that replayed commits.
#[cfg(unix)]
fn assert_replayed(fixture: &Fixture, label: &str, subjects: Option<&str>) {
    let repo = &fixture.overlay;
    let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, false, None, false);
    let warnings = String::from_utf8_lossy(&warnings);
    assert_eq!(
        outcome.status,
        PullOverlayStatus::Changed,
        "{label}: {warnings}"
    );
    if let Some(subjects) = subjects {
        assert_eq!(git_text(repo, &["log", "--format=%s"]), subjects, "{label}");
    }
    // Still on its branch, which still follows the same upstream.
    let ahead = git_text(repo, &["rev-list", "--count", "HEAD..@{upstream}"]);
    assert_eq!(ahead, "0\n", "{label}");
    assert_only_work_tree(repo);
}

#[cfg(unix)]
#[test]
fn commits_are_replayed_beside_edits() {
    // Each commit is the user's own, or one that the upstream has dropped.
    let cases: [(&str, &str, &str); 2] = [
        ("an edit in another file", "home/other.txt", "v1\n"),
        (
            "an edit in the file of the commit",
            "home/mine.txt",
            "committed\n",
        ),
    ];
    for (label, edited, committed) in cases {
        let fixture = Fixture::new("overlay-replay");
        put_staged(&fixture.origin, "home/other.txt", "v1\n");
        commit(&fixture.origin, "other");
        git(&fixture.overlay, &["pull", "-q", "--ff-only"]);
        put_staged(&fixture.origin, "home/overlay.txt", "news\n");
        commit(&fixture.origin, "news");
        let repo = &fixture.overlay;
        put_staged(repo, "home/mine.txt", "committed\n");
        commit(repo, "mine");
        // A merge without a change of its own is no obstacle.
        git(repo, &["checkout", "-q", "-b", "side", "HEAD~1"]);
        put_staged(repo, "home/side.txt", "side\n");
        commit(repo, "side");
        git(repo, &["checkout", "-q", "-"]);
        git(repo, &["checkout", "-q", "-b", "third", "HEAD~1"]);
        put_staged(repo, "home/third.txt", "third\n");
        commit(repo, "third");
        git(repo, &["checkout", "-q", "-"]);
        git(repo, &["merge", "-q", "--no-edit", "side", "third"]);
        put(repo, edited, "edit\n");
        put_staged(repo, "home/staged.txt", "staged\n");
        // A commit gate must not run. The path is set, because the host's
        // settings can name another one.
        let hooks = repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        for hook in ["pre-rebase", "post-checkout", "prepare-commit-msg"] {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(hooks.join(hook), "#!/bin/sh\ntouch ../ran; exit 1\n").unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(hooks.join(hook), mode).unwrap();
        }
        git(
            repo,
            &["config", "core.hooksPath", &hooks.to_string_lossy()],
        );
        // What a killed update leaves.
        put(&repo.join(".git"), "dot-replay/home/left.txt", "left\n");

        let first = git_text(repo, &["log", "--reverse", "--format=%s"]);
        let first = first.lines().next().unwrap().to_string();
        assert_replayed(&fixture, label, None);
        assert_eq!(git_text(repo, &["rev-list", "--merges", "HEAD"]), "");
        let log = git_text(repo, &["log", "--format=%s"]);
        let (mine, theirs) = log.split_at(log.find("news\n").unwrap());
        let mut mine: Vec<&str> = mine.lines().collect();
        mine.sort_unstable();
        assert_eq!(mine, ["mine", "side", "third"], "{label}");
        assert_eq!(theirs, format!("news\nother\n{first}\n"), "{label}");
        let after = files(repo);
        assert_eq!(after["home/overlay.txt"].1, "news\n", "{label}");
        assert_eq!(after[edited].1, "edit\n", "{label}");
        let blob = git_text(repo, &["show", &format!("HEAD:{edited}")]);
        assert_eq!(blob, committed, "{label}");
        assert_eq!(
            git_text(repo, &["status", "--porcelain"]),
            format!(" M {edited}\nA  home/staged.txt\n"),
            "{label}"
        );
    }
}

/// The first commit is upstream too, and the second one is on the same line, so
/// a merge with the upstream would be in conflict.
#[cfg(unix)]
#[test]
fn a_merge_and_a_commit_that_the_upstream_has_do_not_hold_up_an_update() {
    let fixture = Fixture::new("overlay-replay-picked");
    let repo = &fixture.overlay;
    git(repo, &["checkout", "-q", "-b", "side"]);
    put_staged(repo, "home/side.txt", "side\n");
    commit(repo, "side");
    git(repo, &["checkout", "-q", "-"]);
    for text in ["1\n", "2\n"] {
        put_staged(repo, "home/overlay.txt", text);
        commit(repo, "mine");
    }
    git(repo, &["merge", "-q", "--no-edit", "side"]);
    put_staged(repo, "home/edited.txt", "edit\n");
    put_staged(&fixture.origin, "home/overlay.txt", "1\n");
    commit(&fixture.origin, "mine");
    put_staged(&fixture.origin, "home/other.txt", "news\n");
    commit(&fixture.origin, "news");

    assert_replayed(&fixture, "picked", None);
    let after = files(repo);
    for (file, text) in [
        ("home/overlay.txt", "2\n"),
        ("home/side.txt", "side\n"),
        ("home/other.txt", "news\n"),
        ("home/edited.txt", "edit\n"),
    ] {
        assert_eq!(after[file].1, text, "{file}");
    }
}

#[cfg(unix)]
#[test]
fn a_rewritten_upstream_is_pulled_beside_an_edit() {
    let fixture = Fixture::new("overlay-rewritten");
    put_staged(&fixture.origin, "home/other.txt", "v1\n");
    commit(&fixture.origin, "other");
    git(&fixture.overlay, &["pull", "-q", "--ff-only"]);
    put_staged(&fixture.origin, "home/new.txt", "new\n");
    git(
        &fixture.origin,
        &["commit", "-q", "--amend", "-m", "rewritten"],
    );
    put(&fixture.overlay, "home/overlay.txt", "edit\n");
    let first = git_text(&fixture.overlay, &["log", "-1", "--format=%s", "HEAD~1"]);
    // Git drops the old commit, because it adds nothing any more.
    assert_replayed(&fixture, "rewritten", Some(&format!("rewritten\n{first}")));
    let after = files(&fixture.overlay);
    assert_eq!(after["home/new.txt"].1, "new\n");
    assert_eq!(after["home/overlay.txt"].1, "edit\n");
}

/// The upstream got other author names in all of its history or in all but the
/// first commit. A merge there, resolved by hand, is in conflict if it is
/// replayed. The commit of the user takes back the last one of the upstream, so
/// its files are those of an older commit. If the user then picks that one again,
/// the new commit also has its date and title.
#[cfg(unix)]
#[test]
fn a_rewritten_upstream_with_merges_is_pulled_beside_an_edit() {
    for (keeps_first, picks_again) in [(false, false), (true, false), (false, true)] {
        let fixture = Fixture::new("overlay-rewritten-merges");
        let (origin, repo) = (&fixture.origin, &fixture.overlay);
        let first = git_text(origin, &["rev-parse", "HEAD"]);
        git(origin, &["checkout", "-q", "-b", "side"]);
        put_staged(origin, "home/line.txt", "side\n");
        commit(origin, "side");
        git(origin, &["checkout", "-q", "-"]);
        put_staged(origin, "home/line.txt", "main\n");
        commit(origin, "main");
        git(
            origin,
            &["merge", "-q", "-s", "ours", "--no-commit", "side"],
        );
        put_staged(origin, "home/line.txt", "both\n");
        commit(origin, "merge");
        put_staged(origin, "home/last.txt", "last\n");
        commit(origin, "last");
        git(repo, &["pull", "-q", "--ff-only"]);
        git(repo, &["rm", "-q", "home/last.txt"]);
        commit(repo, "mine");
        if picks_again {
            git(repo, &["cherry-pick", "HEAD~1"]);
        }
        put(repo, "home/overlay.txt", "edit\n");

        let range = match keeps_first {
            true => format!("--reference-excluded-parents ^{}", first.trim_end()),
            false => String::new(),
        };
        let rewrite = format!(
            "git fast-export {range} $(git symbolic-ref HEAD) \
             | sed 's/^author [^<]*/author Other /' | git fast-import --quiet --force"
        );
        let mut shell = std::process::Command::new("sh");
        let done = dot_test_support::isolate_git(&mut shell)
            .args(["-c", &rewrite])
            .current_dir(origin)
            .status()
            .unwrap();
        assert!(done.success());
        put_staged(origin, "home/other.txt", "news\n");
        commit(origin, "news");

        let label = format!("keeps_first={keeps_first} picks_again={picks_again}");
        assert_replayed(&fixture, &label, None);
        let log = git_text(repo, &["log", "--first-parent", "--format=%s", "-6"]);
        let mine = if picks_again {
            "last\nmine\n"
        } else {
            "mine\n"
        };
        let expected = format!("{mine}news\nlast\nmerge\nmain\n");
        assert!(log.starts_with(&expected), "{label}: {log}");
        let after = files(repo);
        assert_eq!(after["home/line.txt"].1, "both\n", "{label}");
        assert_eq!(after["home/other.txt"].1, "news\n", "{label}");
        assert_eq!(after["home/overlay.txt"].1, "edit\n", "{label}");
        let has_last = after.contains_key("home/last.txt");
        assert_eq!(has_last, picks_again, "{label}");
    }
}

/// Git knows the work tree of a killed update, but its directory is gone, or it
/// is still there and half filled. Git locks it until it is filled.
#[cfg(unix)]
#[test]
fn a_replay_that_was_killed_does_not_hold_up_the_next_one() {
    for (gone, locked) in [(true, false), (true, true), (false, false), (false, true)] {
        let fixture = Fixture::new("overlay-replay-killed");
        diverge_cleanly(&fixture);
        let repo = &fixture.overlay;
        put_staged(repo, "home/edited.txt", "edit\n");
        let dir = repo.join(".git/dot-replay");
        let path = dir.to_str().unwrap();
        git(repo, &["worktree", "add", "-q", "--detach", path, "HEAD"]);
        if locked {
            git(repo, &["worktree", "lock", path]);
        }
        if gone {
            std::fs::remove_dir_all(&dir).unwrap();
        } else {
            put(&dir, "home/overlay.txt", "half\n");
        }
        let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, false, None, false);
        let warnings = String::from_utf8_lossy(&warnings);
        assert_eq!(
            outcome.status,
            PullOverlayStatus::Changed,
            "gone={gone} locked={locked}: {warnings}"
        );
        assert_only_work_tree(repo);
        assert_eq!(files(repo)["home/edited.txt"].1, "edit\n");
    }
}

/// The update was killed after the checkout had moved to the merge of the old and
/// the replayed commits. A rebase of both would be in conflict.
#[cfg(unix)]
#[test]
fn an_update_that_was_killed_before_its_last_step_is_completed() {
    for more_news in [true, false] {
        let fixture = Fixture::new("overlay-replay-bridge");
        let repo = &fixture.overlay;
        for text in ["1\n", "2\n", "3\n"] {
            put_staged(repo, "home/mine.txt", text);
            commit(repo, "mine");
        }
        put_staged(&fixture.origin, "home/other.txt", "news\n");
        commit(&fixture.origin, "news");
        put(repo, "home/overlay.txt", "edit\n");
        // The reflog has the merge, as Git had it for a moment.
        let (outcome, _, _) = fixture.pull(&fixture.origin_text, false, None, false);
        assert_eq!(outcome.status, PullOverlayStatus::Changed);
        let tip = git_text(repo, &["rev-parse", "HEAD"]);
        let bridge = git_text(repo, &["rev-parse", "HEAD@{1}"]);
        let parents = git_text(repo, &["log", "-1", "--format=%P", bridge.trim_end()]);
        assert!(parents.trim_end().ends_with(tip.trim_end()), "{parents}");
        git(repo, &["update-ref", "HEAD", bridge.trim_end()]);
        // Dot does not run it for this step either. A fetch does, for other refs.
        let hook = repo.join(".git/hooks/reference-transaction");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\n! grep -q ' refs/heads/'\n").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&hook, mode).unwrap();
        let hooks = hook.parent().unwrap().to_string_lossy();
        git(repo, &["config", "core.hooksPath", &hooks]);

        let mut expected = "mine\nmine\nmine\nnews\n".to_string();
        let mut status = PullOverlayStatus::Current;
        if more_news {
            put_staged(&fixture.origin, "home/other.txt", "more\n");
            commit(&fixture.origin, "more");
            expected = "mine\nmine\nmine\nmore\nnews\n".to_string();
            status = PullOverlayStatus::Changed;
        }
        let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, false, None, false);
        let warnings = String::from_utf8_lossy(&warnings);
        assert_eq!(outcome.status, status, "{warnings}");
        let count = format!("-{}", expected.lines().count());
        let log = git_text(repo, &["log", "--format=%s", &count]);
        assert_eq!(log, expected, "more_news={more_news}");
        assert_eq!(files(repo)["home/overlay.txt"].1, "edit\n");
    }
}

/// The merge got to the upstream before it was left, so it is everyone's.
#[cfg(unix)]
#[test]
fn a_bridge_that_the_upstream_has_stays() {
    let fixture = Fixture::new("overlay-replay-pushed");
    let repo = &fixture.overlay;
    diverge_cleanly(&fixture);
    put(repo, "home/overlay.txt", "edit\n");
    let (outcome, _, _) = fixture.pull(&fixture.origin_text, false, None, false);
    assert_eq!(outcome.status, PullOverlayStatus::Changed);
    let bridge = git_text(repo, &["rev-parse", "HEAD@{1}"]);
    git(repo, &["update-ref", "HEAD", bridge.trim_end()]);
    git(&fixture.origin, &["checkout", "-q", "--detach"]);
    let target = format!("HEAD:{}", branch(repo));
    git(repo, &["push", "-q", "origin", &target]);
    for _ in 0..2 {
        let (outcome, _, _) = fixture.pull(&fixture.origin_text, false, None, false);
        assert_eq!(outcome.status, PullOverlayStatus::Current);
        assert_eq!(git_text(repo, &["rev-parse", "HEAD"]), bridge);
    }
}

#[cfg(unix)]
#[test]
fn a_leftover_replay_goes_with_the_next_update_that_needs_none() {
    let fixture = Fixture::new("overlay-replay-leftover");
    let repo = &fixture.overlay;
    let dir = repo.join(".git/dot-replay");
    let path = dir.to_str().unwrap();
    git(repo, &["worktree", "add", "-q", "--detach", path, "HEAD"]);
    put_staged(&fixture.origin, "home/other.txt", "news\n");
    commit(&fixture.origin, "news");
    let (outcome, _, _) = fixture.pull(&fixture.origin_text, false, None, false);
    assert_eq!(outcome.status, PullOverlayStatus::Changed);
    assert_only_work_tree(repo);
}

/// With these settings the work tree of the replay would be the live one, or the
/// rebase would move the user's branches.
#[cfg(unix)]
#[test]
fn a_replay_stays_in_its_work_tree_whatever_the_user_has_set() {
    for applies in [true, false] {
        let fixture = Fixture::new("overlay-replay-settings");
        let repo = &fixture.overlay;
        diverge_cleanly(&fixture);
        if !applies {
            put_staged(repo, "home/new.txt", "mine\n");
            commit(repo, "conflict");
        }
        // Only the index has this edit, so a rebase in the live files could run.
        git(repo, &["rm", "-q", "--cached", "home/overlay.txt"]);
        git(repo, &["branch", "other"]);
        git(repo, &["config", "core.repositoryFormatVersion", "1"]);
        git(repo, &["config", "extensions.worktreeConfig", "true"]);
        git(repo, &["config", "core.worktree", &repo.to_string_lossy()]);
        git(repo, &["config", "rebase.updateRefs", "true"]);
        git(repo, &["config", "worktree.useRelativePaths", "true"]);
        let other = git_text(repo, &["rev-parse", "other"]);
        let config = std::fs::read_to_string(repo.join(".git/config")).unwrap();
        let mut expected = files(repo);

        let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, false, None, false);
        let warnings = String::from_utf8_lossy(&warnings);
        let status = if applies {
            expected.insert("home/new.txt".into(), (0o644, "new\n".into()));
            PullOverlayStatus::Changed
        } else {
            PullOverlayStatus::LocalEdits
        };
        assert_eq!(outcome.status, status, "applies={applies}: {warnings}");
        assert_eq!(files(repo), expected, "applies={applies}");
        assert_eq!(git_text(repo, &["rev-parse", "other"]), other);
        assert_eq!(
            std::fs::read_to_string(repo.join(".git/config")).unwrap(),
            config
        );
        assert_only_work_tree(repo);
    }
}

#[cfg(unix)]
#[test]
fn a_commit_during_the_replay_is_kept() {
    let fixture = Fixture::new("overlay-replay-late");
    let repo = &fixture.overlay;
    put_staged(&fixture.origin, ".gitattributes", "late.txt filter=late\n");
    put_staged(&fixture.origin, "home/late.txt", "v1\n");
    commit(&fixture.origin, "late.txt");
    git(repo, &["pull", "-q", "--ff-only"]);
    diverge_cleanly(&fixture);
    put_staged(repo, "home/edited.txt", "edit\n");
    // The filter runs when Git fills the other work tree.
    let ran = repo.join(".git/ran");
    let smudge = format!(
        "sh -c 'cat; [ -e {ran} ] || {{ : >{ran}; env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE git -C {repo} commit --allow-empty -qm LATE -- home/overlay.txt; }}'",
        ran = ran.display(),
        repo = repo.display(),
    );
    git(repo, &["config", "filter.late.smudge", &smudge]);

    let (outcome, _, _) = fixture.pull(&fixture.origin_text, false, None, false);
    assert!(ran.exists());
    assert_eq!(outcome.status, PullOverlayStatus::Failed);
    let last = || git_text(repo, &["log", "-1", "--format=%s"]);
    assert_eq!(last(), "LATE\n");
    assert_eq!(files(repo)["home/edited.txt"].1, "edit\n");

    let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, false, None, false);
    let warnings = String::from_utf8_lossy(&warnings);
    assert_eq!(outcome.status, PullOverlayStatus::Changed, "{warnings}");
    assert_eq!(last(), "LATE\n");
    assert_eq!(files(repo)["home/new.txt"].1, "new\n");
}

#[cfg(unix)]
#[test]
fn a_file_with_only_a_new_time_is_pulled() {
    let (status, warnings, _, after) = pull_edited(
        false,
        |root| put(root, "home/overlay.txt", "news\n"),
        |root| {
            std::fs::File::options()
                .write(true)
                .open(root.join("home/overlay.txt"))
                .and_then(|file| file.set_modified(std::time::UNIX_EPOCH))
                .unwrap();
        },
    );
    assert_eq!(status, PullOverlayStatus::Changed, "{warnings}");
    assert_eq!(after["home/overlay.txt"].1, "news\n");
}

#[test]
fn an_unmerged_index_fails_every_pull_without_rebasing_over_it() {
    // Optional or not: conflict markers in live overlay files must not
    // read as current, and no rebase may run on top of them.
    for optional in [false, true] {
        let fixture = Fixture::new("overlay-unmerged");
        stage(&fixture.origin, "home/overlay.txt", b"remote\n");
        commit(&fixture.origin, "remote");
        stage(&fixture.overlay, "home/overlay.txt", b"user edit\n");
        // The user's own pull, or that of a Dot that did not look first.
        git(&fixture.overlay, &["pull", "-q", "--rebase", "--autostash"]);
        stage(&fixture.origin, "home/later.txt", b"later\n");
        commit(&fixture.origin, "later");
        let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, optional, None, false);
        let warnings = String::from_utf8_lossy(&warnings);
        assert_eq!(
            outcome.status,
            PullOverlayStatus::Failed,
            "optional={optional}: {warnings}"
        );
        assert!(warnings.contains("home/overlay.txt"), "{warnings}");
        assert!(
            warnings.contains(&format!("git -C {} stash list", fixture.overlay_text)),
            "{warnings}"
        );
        assert!(!fixture.overlay.join("home/later.txt").exists());
        // Cron keeps failing but does not repeat the warning.
        let (outcome, _, warnings) =
            fixture.pull_with(&fixture.origin_text, optional, None, false, true, &[]);
        assert_eq!(outcome.status, PullOverlayStatus::Failed);
        assert!(
            !String::from_utf8_lossy(&warnings).contains("home/overlay.txt"),
            "{}",
            String::from_utf8_lossy(&warnings)
        );
    }
}

#[test]
fn a_conflicted_merge_in_progress_is_skipped_not_failed() {
    // Unmerged entries from the user's own merge are their work in
    // progress: skip with rc 0 (optional overlays included) instead
    // of failing the update or pointing at the stash.
    for optional in [false, true] {
        let fixture = Fixture::new("overlay-merge");
        git(&fixture.overlay, &["checkout", "-q", "-b", "side"]);
        stage(&fixture.overlay, "home/overlay.txt", b"side\n");
        commit(&fixture.overlay, "side");
        git(&fixture.overlay, &["checkout", "-q", "-"]);
        stage(&fixture.overlay, "home/overlay.txt", b"main\n");
        commit(&fixture.overlay, "main");
        assert_eq!(
            git_status(&fixture.overlay, &["merge", "-q", "side"]),
            Some(1)
        );
        let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, optional, None, false);
        let warnings = String::from_utf8_lossy(&warnings);
        assert_eq!(
            outcome.status,
            PullOverlayStatus::Skipped,
            "optional={optional}: {warnings}"
        );
        assert!(warnings.contains("merge"), "{warnings}");
        assert!(!warnings.contains("stash"), "{warnings}");
        assert!(fixture.overlay.join(".git/MERGE_HEAD").exists());
    }
}

#[test]
fn stranded_warnings_repeat_under_cron_only_when_the_state_changes() {
    let detached = Fixture::new("overlay-detached-cron");
    git(&detached.overlay, &["checkout", "-q", "--detach"]);
    let warned = |quiet| {
        let (outcome, _, warnings) =
            detached.pull_with(&detached.origin_text, false, None, false, quiet, &[]);
        assert_eq!(outcome.status, PullOverlayStatus::Skipped);
        String::from_utf8_lossy(&warnings).contains("detached")
    };
    assert!(warned(true));
    assert!(!warned(true));
    assert!(warned(false));
    stage(&detached.overlay, "home/pinned.txt", b"pinned\n");
    commit(&detached.overlay, "pinned");
    assert!(warned(true));
    assert!(!warned(true));
}

#[test]
fn changed_with_many_sibling_updates_succeeds() {
    // 40 updated siblings under one parent make the in-memory parent
    // snapshot far longer than NAME_MAX; it is text, never a path,
    // so a successful rebase still reports Changed on both the loud
    // and the optional pull paths.
    for optional in [false, true] {
        let fixture = Fixture::new("overlay-many-siblings");
        for index in 0..40 {
            stage(
                &fixture.origin,
                &format!("home/sibling-{index:02}"),
                b"sibling\n",
            );
        }
        commit(&fixture.origin, "many siblings");
        let (outcome, _, warnings) = fixture.pull(&fixture.origin_text, optional, None, false);
        assert_eq!(
            outcome.status,
            PullOverlayStatus::Changed,
            "optional={optional}: {}",
            String::from_utf8_lossy(&warnings)
        );
        assert_eq!(
            std::fs::read(fixture.overlay.join("home/sibling-39")).unwrap(),
            b"sibling\n"
        );
    }
}

#[test]
fn counted_verbose_rows_report_clone_and_current_without_changing_status() {
    let clone = Fixture::new("overlay-clone-ui");
    std::fs::remove_dir_all(&clone.overlay).unwrap();
    let (outcome, out, _) = clone.pull(&clone.origin_text, false, Some("1"), true);
    assert_eq!(outcome.status, PullOverlayStatus::Cloned);
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("cloning"));
    assert!(out.contains("cloned"));

    let current = Fixture::new("overlay-current-ui");
    let (outcome, out, _) = current.pull(&current.origin_text, false, Some("1"), true);
    assert_eq!(outcome.status, PullOverlayStatus::Current);
    assert!(
        out.is_empty(),
        "the generation fast path returns before UI output"
    );
}

/// Status plus warnings text, for tests that only need those parts.
trait CloneParts {
    fn clone_parts(self) -> (PullOverlayStatus, String);
}

impl CloneParts for (PullOverlayOutcome, Vec<u8>, Vec<u8>) {
    fn clone_parts(self) -> (PullOverlayStatus, String) {
        (self.0.status, String::from_utf8_lossy(&self.2).into_owned())
    }
}
