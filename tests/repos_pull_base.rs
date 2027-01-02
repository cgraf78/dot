//! Native contracts for base-repository pull orchestration.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use dot::log::Log;
use dot::repos_base::{Base, Topology};
use dot::repos_overlays::{DestinationInputs, QuarantineInputs, RollbackSnapshot};
use dot::repos_pull::{PullBaseInputs, PullBaseOutcome, PullStatus, SkipReason, pull_base};
use dot::repos_pull_queries::CandidateEnv;
use dot_test_support::TempDir;

fn git(root: &Path, args: &[&str]) {
    let output = dot_test_support::git()
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stage(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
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

struct Side {
    _scope: TempDir,
    home: PathBuf,
    origin: PathBuf,
    manifest: String,
    legacy: String,
}

impl Side {
    fn new(case: &str) -> Self {
        let scope = TempDir::new("pull-base").unwrap();
        let origin = scope.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-q"]);
        stage(&origin, "base.txt", b"v1\n");
        commit(&origin, "seed");
        let home = scope.path().join("home");
        let output = dot_test_support::git()
            .args(["clone", "-q"])
            .arg(&origin)
            .arg(&home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "clone: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // `pull_base` runs git with the host's config; a repo-local
        // identity keeps its rebase commits working on
        // hosts (CI) with none configured.
        git(&home, &["config", "user.name", "t"]);
        git(&home, &["config", "user.email", "t@t"]);
        match case {
            "skipped" => git(&home, &["branch", "--unset-upstream"]),
            "changed" => {
                stage(&origin, "newfile.txt", b"from origin\n");
                commit(&origin, "add newfile");
            }
            "conflict-backup" => {
                stage(&origin, "clash.txt", b"origin clash\n");
                commit(&origin, "add clash");
                stage(&home, "clash.txt", b"user clash\n");
            }
            "diverged" => {
                stage(&home, "base.txt", b"home change\n");
                commit(&home, "home change");
                stage(&origin, "base.txt", b"origin change\n");
                commit(&origin, "origin change");
            }
            "invalid-candidate" => {
                stage(&origin, ".dotfiles/evil", b"x\n");
                commit(&origin, "add evil");
            }
            "current" | "current-quiet" => {}
            _ => unreachable!(),
        }
        let home_text = home.to_string_lossy();
        let manifest = format!("{home_text}/manifest.tsv");
        let legacy = format!("{home_text}/legacy.tsv");
        Self {
            _scope: scope,
            home,
            origin,
            manifest,
            legacy,
        }
    }
}

/// Run [`pull_base`] against `side` with a hermetic ordinary
/// topology, returning the outcome plus both captured streams.
fn run(side: &Side, quiet: bool, verbose: bool) -> (PullBaseOutcome, Vec<u8>, Vec<u8>) {
    run_in(side, Topology::Ordinary, quiet, verbose)
}

/// [`run`] with an explicit topology; `Separate` points the client
/// git dir at the clone's `.git`, like the production `~/.dotfiles`.
fn run_in(
    side: &Side,
    topology: Topology,
    quiet: bool,
    verbose: bool,
) -> (PullBaseOutcome, Vec<u8>, Vec<u8>) {
    run_with(side, topology, quiet, verbose, &[])
}

/// [`run`] for a client where Dot has set `links` (path and target).
fn run_linked(side: &Side, links: &[(&str, &str)]) -> (PullBaseOutcome, Vec<u8>, Vec<u8>) {
    run_all(side, Topology::Ordinary, false, false, &[], links)
}

/// [`run_in`] with extra rebase arguments (for example `--exec` to
/// stop the rebase without a conflict).
fn run_with(
    side: &Side,
    topology: Topology,
    quiet: bool,
    verbose: bool,
    extra: &[&str],
) -> (PullBaseOutcome, Vec<u8>, Vec<u8>) {
    run_all(side, topology, quiet, verbose, extra, &[])
}

/// [`run_with`] and [`run_linked`] together.
fn run_all(
    side: &Side,
    topology: Topology,
    quiet: bool,
    verbose: bool,
    extra: &[&str],
    links: &[(&str, &str)],
) -> (PullBaseOutcome, Vec<u8>, Vec<u8>) {
    let extra: Vec<OsString> = extra.iter().map(OsString::from).collect();
    let home = side.home.to_string_lossy().into_owned();
    let client_git_dir = match topology {
        Topology::Separate => format!("{home}/.git"),
        _ => String::new(),
    };
    let base = Base {
        topology,
        client_git_dir,
        home: home.clone(),
    };
    let candidate = CandidateEnv {
        home: home.clone(),
        checkout: format!("{home}/.local/share/cgraf78/dot"),
        pwd: home.clone(),
        source_root: env!("CARGO_MANIFEST_DIR").into(),
        state_home: format!("{home}/.local/state"),
        install_root: format!("{home}/.local/share"),
        provider_state: format!("{home}/.local/state/shdeps"),
        overlay_paths: Vec::new(),
        init_backup: None,
        config_file: None,
    };
    let dest = DestinationInputs {
        pwd: home.clone(),
        home: home.clone(),
        xdg_state_home: None,
        install_dir: None,
        state_dir: None,
        overlay_paths: Vec::new(),
        init_backup: None,
    };
    let mut moves = dot::temp::MoveCache::default();
    let tool = moves.tool().unwrap();
    let log = Log::new(false, false);
    let quarantine = (!links.is_empty()).then(|| QuarantineInputs {
        snapshot: RollbackSnapshot {
            paths: links.iter().map(|link| link.0.to_string()).collect(),
            targets: links.iter().map(|link| link.1.to_string()).collect(),
        },
        context: dest.clone(),
        tool: tool.clone(),
    });
    let inputs = PullBaseInputs {
        base: &base,
        candidate: &candidate,
        quarantine,
        overlays: &[],
        dest: &dest,
        manifest: &side.manifest,
        legacy_manifest: &side.legacy,
        euid: dot::temp::current_uid().unwrap(),
        source_root: Path::new(env!("CARGO_MANIFEST_DIR")),
        tmp: &side.home,
        tool: &tool,
        extra_args: &extra,
        quiet,
        verbose,
        log: &log,
        terminal: false,
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let outcome = pull_base(&inputs, &mut moves, &mut stdout, &mut stderr);
    (outcome, stdout, stderr)
}

/// Exit status of a raw git query in `root` (hermetic config).
fn git_status(root: &Path, args: &[&str]) -> Option<i32> {
    dot_test_support::git()
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .code()
}

/// Stdout of a raw git query in `root` (hermetic config).
fn git_stdout(root: &Path, args: &[&str]) -> String {
    let output = dot_test_support::git()
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Proof that a rebase really started and was aborted: one that never
/// started would leave the same bytes behind.
fn assert_rebase_aborted(root: &Path) {
    let reflog = git_stdout(root, &["reflog", "-n", "5", "--format=%gs"]);
    assert!(reflog.contains("rebase (abort)"), "{reflog}");
    assert_eq!(git_stdout(root, &["stash", "list"]), "");
}

/// Whether `root` has a rebase in progress (either backend).
fn rebase_in_progress(root: &Path) -> bool {
    root.join(".git/rebase-merge").exists() || root.join(".git/rebase-apply").exists()
}

#[test]
fn pull_base_preserves_status_failure_backup_and_candidate_safety_rows() {
    for (case, quiet, verbose, expected_status, expected_rc) in [
        ("skipped", false, false, PullStatus::Skipped, 0),
        ("current", false, true, PullStatus::Current, 0),
        ("current-quiet", true, false, PullStatus::Current, 0),
        ("changed", false, false, PullStatus::Changed, 0),
        ("conflict-backup", false, false, PullStatus::Changed, 0),
        ("diverged", false, false, PullStatus::Failed, 1),
        ("invalid-candidate", false, false, PullStatus::Failed, 1),
    ] {
        let side = Side::new(case);
        let (outcome, _stdout, _stderr) = run(&side, quiet, verbose);
        assert_eq!(outcome.status, expected_status, "{case}");
        assert_eq!(outcome.rc, expected_rc, "{case}");
        match case {
            "changed" => assert_eq!(
                std::fs::read(side.home.join("newfile.txt")).unwrap(),
                b"from origin\n"
            ),
            "conflict-backup" => {
                assert_eq!(
                    std::fs::read(side.home.join("clash.txt")).unwrap(),
                    b"origin clash\n"
                );
                let backups = std::fs::read_dir(side.home.join(".dot-backup/pull"))
                    .unwrap()
                    .flatten()
                    .collect::<Vec<_>>();
                assert_eq!(backups.len(), 1);
            }
            "invalid-candidate" => assert!(!side.home.join(".dotfiles/evil").exists()),
            "diverged" => {
                // The failed rebase is aborted: the live file keeps the
                // local commit's bytes instead of conflict markers, and
                // HEAD is back on its branch.
                assert_eq!(
                    std::fs::read(side.home.join("base.txt")).unwrap(),
                    b"home change\n"
                );
                assert!(!rebase_in_progress(&side.home));
                assert_eq!(
                    git_status(&side.home, &["symbolic-ref", "-q", "HEAD"]),
                    Some(0)
                );
                assert_rebase_aborted(&side.home);
            }
            _ => {}
        }
        assert!(!side.manifest.ends_with(".pending"));
        assert!(side.origin.is_dir());
    }
}

#[test]
fn pull_base_changed_with_many_sibling_updates_succeeds() {
    // The parent snapshot repeats one `identity\t.config` record per
    // updated file, so 40 siblings make its text far longer than
    // NAME_MAX. The snapshot is in-memory text, never a path: a
    // successful rebase must still report Changed with rc 0.
    let side = Side::new("current");
    stage(&side.origin, ".config/seed", b"seed\n");
    commit(&side.origin, "seed config");
    assert_eq!(run(&side, false, false).0.status, PullStatus::Changed);
    for index in 0..40 {
        stage(
            &side.origin,
            &format!(".config/sibling-{index:02}"),
            b"sibling\n",
        );
    }
    commit(&side.origin, "many siblings");
    let (outcome, _stdout, stderr) = run(&side, false, false);
    assert_eq!(
        outcome.status,
        PullStatus::Changed,
        "{}",
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(outcome.rc, 0);
    assert_eq!(
        std::fs::read(side.home.join(".config/sibling-39")).unwrap(),
        b"sibling\n"
    );
}

#[test]
fn pull_base_failed_rebase_is_aborted_and_not_repeated() {
    // A conflicting rebase must not strand HEAD mid-rebase. With an
    // uncommitted edit, even to another file, it never runs here.
    let side = Side::new("diverged");
    stage(&side.home, "other.txt", b"seed\n");
    commit(&side.home, "home other");
    stage(&side.home, "other.txt", b"user edit\n");
    let (outcome, _stdout, stderr) = run(&side, false, false);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.skip, Some(SkipReason::LocalEdits), "{stderr}");
    assert!(
        stderr.contains(
            "has commits that cannot be replayed on its upstream, and also uncommitted edits: other.txt; "
        ),
        "{stderr}"
    );
    assert_eq!(abort_count(&side.home), 0);
    commit(&side.home, "home edit");
    let (outcome, _stdout, _stderr) = run(&side, false, false);
    assert_eq!(outcome.status, PullStatus::Failed);
    assert_eq!(outcome.rc, 1);
    assert!(!rebase_in_progress(&side.home));
    assert_rebase_aborted(&side.home);
    assert_eq!(
        std::fs::read(side.home.join("other.txt")).unwrap(),
        b"user edit\n"
    );
    assert_eq!(
        std::fs::read(side.home.join("base.txt")).unwrap(),
        b"home change\n"
    );
    // The next run reports the same conflict as failed (never a
    // skip) without replaying it over the live files again.
    let (again, _stdout, stderr) = run(&side, false, false);
    assert_eq!(again.status, PullStatus::Failed);
    assert_eq!(again.rc, 1);
    assert!(
        String::from_utf8_lossy(&stderr).contains("failed to rebase onto its upstream"),
        "{}",
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(abort_count(&side.home), 1);
    assert_eq!(
        std::fs::read(side.home.join("other.txt")).unwrap(),
        b"user edit\n"
    );
}

/// Number of `rebase (abort)` entries in the HEAD reflog.
fn abort_count(root: &Path) -> usize {
    git_stdout(root, &["reflog", "--format=%gs"])
        .lines()
        .filter(|line| line.starts_with("rebase (abort)"))
        .count()
}

#[test]
fn pull_base_retries_a_conflict_once_either_side_moves() {
    let side = Side::new("diverged");
    // A quiet pull hides what Git says, but still tells the reason.
    let first = run(&side, true, false).0;
    assert_eq!(first.status, PullStatus::Failed);
    assert_eq!(
        first.reason.expect("reason").text,
        "CONFLICT (content): Merge conflict in base.txt"
    );
    assert_eq!(abort_count(&side.home), 1);
    let repeated = run(&side, true, false).0;
    assert_eq!(
        repeated.reason.expect("reason").text,
        "the rebase onto the upstream failed on an earlier run"
    );
    // A new upstream commit is a new pair: the rebase runs again.
    stage(&side.origin, "later.txt", b"later\n");
    commit(&side.origin, "later");
    assert_eq!(run(&side, false, false).0.status, PullStatus::Failed);
    assert_eq!(abort_count(&side.home), 2);
    // Dropping the conflicting local commit lets the pull succeed,
    // which also clears the recorded conflict.
    git(&side.home, &["reset", "-q", "--hard", "HEAD~1"]);
    assert_eq!(run(&side, false, false).0.status, PullStatus::Changed);
    assert!(!side.home.join(".git/dot-rebase-failed").exists());
    assert_eq!(
        std::fs::read(side.home.join("later.txt")).unwrap(),
        b"later\n"
    );
}

#[test]
fn pull_base_failed_rebase_is_aborted_in_separate_topology() {
    // Production bases use `--git-dir=~/.dotfiles --work-tree=$HOME`;
    // the abort must resolve rebase state through that prefix too.
    let side = Side::new("diverged");
    let (outcome, _stdout, _stderr) = run_in(&side, Topology::Separate, false, false);
    assert_eq!(outcome.status, PullStatus::Failed);
    assert!(!rebase_in_progress(&side.home));
    assert_rebase_aborted(&side.home);
    assert_eq!(
        std::fs::read(side.home.join("base.txt")).unwrap(),
        b"home change\n"
    );
    assert_eq!(
        git_status(&side.home, &["symbolic-ref", "-q", "HEAD"]),
        Some(0)
    );
}

#[test]
fn pull_base_skips_a_rebase_the_user_started() {
    // A rebase dot did not start (the user's own, paused at a conflict,
    // `edit`, or `break`) has a detached HEAD and no `@{u}`. It must
    // warn and skip with rc 0: failing would skip every later stage
    // each cycle, and dot must never tell the user to abort it.
    let side = Side::new("diverged");
    git(&side.home, &["fetch", "-q", "origin"]);
    assert_eq!(
        git_status(
            &side.home,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "rebase",
                "origin/HEAD"
            ]
        ),
        Some(1)
    );
    assert!(rebase_in_progress(&side.home));
    let (outcome, _stdout, stderr) = run(&side, false, false);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.status, PullStatus::Skipped, "{stderr}");
    assert_eq!(outcome.rc, 0);
    assert!(stderr.contains("dot did not start"), "{stderr}");
    assert!(!stderr.contains("--abort"), "{stderr}");
    assert!(rebase_in_progress(&side.home));
    assert_eq!(abort_count(&side.home), 0);
}

#[test]
fn pull_base_warns_and_skips_a_detached_head() {
    // A bare detached HEAD is a user action (bisect, pinned commit):
    // it must be visible, but not fail and freeze every cycle.
    let side = Side::new("changed");
    git(&side.home, &["checkout", "-q", "--detach"]);
    let (outcome, _stdout, stderr) = run(&side, false, false);
    assert_eq!(outcome.status, PullStatus::Skipped);
    assert_eq!(outcome.rc, 0);
    assert!(
        String::from_utf8_lossy(&stderr).contains("detached"),
        "{}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(!side.home.join("newfile.txt").exists());
}

/// Seed `side` with a local commit and an upstream commit that touch
/// different files, so a rebase replays cleanly unless something
/// other than a conflict stops it.
fn diverge_cleanly(side: &Side) {
    stage(&side.home, "local.txt", b"local\n");
    commit(&side.home, "local");
    stage(&side.origin, "newfile.txt", b"from origin\n");
    commit(&side.origin, "add newfile");
}

#[test]
fn pull_base_does_not_run_commit_hooks_while_replaying_local_commits() {
    // A hooks directory whose `prepare-commit-msg` fails (like a
    // commit gate configured through a global `core.hooksPath`) must
    // not stop dot's replay of already-committed local commits.
    let side = Side::new("current");
    diverge_cleanly(&side);
    let hooks = side.home.join(".hooks");
    std::fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("prepare-commit-msg");
    dot_test_support::install_fixture_executable(
        &hook,
        "#!/bin/sh\necho gate failed >&2\nexit 1\n",
        0o755,
    )
    .unwrap();
    git(
        &side.home,
        &["config", "core.hooksPath", &hooks.to_string_lossy()],
    );
    let (outcome, _stdout, stderr) = run(&side, false, false);
    assert_eq!(
        outcome.status,
        PullStatus::Changed,
        "{}",
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(
        std::fs::read(side.home.join("newfile.txt")).unwrap(),
        b"from origin\n"
    );
    assert_eq!(
        std::fs::read(side.home.join("local.txt")).unwrap(),
        b"local\n"
    );
}

#[test]
fn pull_base_does_not_replay_a_pair_whose_rebase_failed_without_conflicts() {
    // Any rebase dot had to abort (here an `--exec` that fails, the
    // stand-in for a broken environment) is remembered. A failure
    // without conflicts may be transient, so the same pair is retried
    // once; after a second failure the next cycle no longer checks out
    // upstream in the work tree and hard-resets it. The warning names
    // the checkout.
    let side = Side::new("current");
    diverge_cleanly(&side);
    let exec = ["--exec", "false"];
    for attempt in 1..=2 {
        let (outcome, _stdout, _stderr) = run_with(&side, Topology::Ordinary, false, false, &exec);
        assert_eq!(outcome.status, PullStatus::Failed);
        assert!(!rebase_in_progress(&side.home));
        assert_eq!(abort_count(&side.home), attempt);
    }
    let (again, _stdout, stderr) = run_with(&side, Topology::Ordinary, false, false, &exec);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(again.status, PullStatus::Failed);
    assert_eq!(abort_count(&side.home), 2, "{stderr}");
    assert!(
        stderr.contains("failed to rebase onto its upstream"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("git -C {} pull --rebase", side.home.display())),
        "{stderr}"
    );
}

#[test]
fn pull_base_repeated_failure_hint_uses_the_separate_git_dir() {
    // A `$HOME` work tree with a separate git dir needs both flags;
    // `git -C $HOME` would not find the repository.
    let side = Side::new("current");
    diverge_cleanly(&side);
    let exec = ["--exec", "false"];
    for _ in 0..2 {
        assert_eq!(
            run_with(&side, Topology::Separate, false, false, &exec)
                .0
                .status,
            PullStatus::Failed
        );
    }
    let (again, _stdout, stderr) = run_with(&side, Topology::Separate, false, false, &exec);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(again.status, PullStatus::Failed);
    assert_eq!(abort_count(&side.home), 2, "{stderr}");
    let home = side.home.display();
    assert!(
        stderr.contains(&format!(
            "git --git-dir={home}/.git --work-tree={home} pull --rebase"
        )),
        "{stderr}"
    );
}

/// Start a rebase in `side.home` that stops mid-way (an `--exec`
/// that fails after the first pick) and record it the way dot
/// records its own rebase before running it.
fn strand_dot_rebase(side: &Side, exec: &str) {
    git(&side.home, &["fetch", "-q", "origin"]);
    let head = git_stdout(&side.home, &["rev-parse", "HEAD"]);
    let onto = git_stdout(&side.home, &["rev-parse", "origin/HEAD^{commit}"]);
    std::fs::write(
        side.home.join(".git/dot-rebase-inflight"),
        format!("{} {}\n", head.trim(), onto.trim()),
    )
    .unwrap();
    assert_eq!(
        git_status(
            &side.home,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "rebase",
                "--exec",
                exec,
                "origin/HEAD"
            ]
        ),
        Some(1)
    );
    assert!(rebase_in_progress(&side.home));
}

#[test]
fn pull_base_heals_its_own_interrupted_rebase_and_pulls() {
    // dot killed mid-rebase leaves its recorded pair in progress. The
    // next run proves it is dot's own, aborts it, and pulls normally
    // instead of failing (or skipping) forever.
    let side = Side::new("current");
    diverge_cleanly(&side);
    strand_dot_rebase(&side, "false");
    let (outcome, _stdout, stderr) = run(&side, true, false);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.status, PullStatus::Changed, "{stderr}");
    assert_eq!(outcome.rc, 0);
    assert!(stderr.contains("interrupted"), "{stderr}");
    assert_eq!(abort_count(&side.home), 1);
    assert!(!rebase_in_progress(&side.home));
    assert!(!side.home.join(".git/dot-rebase-inflight").exists());
    assert_eq!(
        std::fs::read(side.home.join("newfile.txt")).unwrap(),
        b"from origin\n"
    );
    assert_eq!(
        std::fs::read(side.home.join("local.txt")).unwrap(),
        b"local\n"
    );
}

#[test]
fn pull_base_reports_its_own_rebase_that_cannot_be_aborted() {
    // When the abort itself fails (here a stale index lock), the
    // rebase is dot's own, so the warning may name the exact abort
    // command for this checkout, and the run fails.
    let side = Side::new("current");
    diverge_cleanly(&side);
    strand_dot_rebase(&side, "touch .git/index.lock; false");
    let (outcome, _stdout, stderr) = run_in(&side, Topology::Separate, true, false);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.status, PullStatus::Failed, "{stderr}");
    assert_eq!(outcome.rc, 1);
    let home = side.home.display();
    assert!(
        stderr.contains(&format!(
            "git --git-dir={home}/.git --work-tree={home} rebase --abort"
        )),
        "{stderr}"
    );
    assert!(rebase_in_progress(&side.home));
}

#[test]
fn pull_base_does_not_heal_its_own_rebase_over_uncommitted_changes() {
    // The heal is a hard reset. If the interrupted rebase's work tree
    // holds changes (for example the user took it over and started
    // resolving), dot leaves it alone, names the abort, and fails.
    let side = Side::new("current");
    diverge_cleanly(&side);
    strand_dot_rebase(&side, "false");
    stage(&side.home, "local.txt", b"resolving\n");
    let (outcome, _stdout, stderr) = run(&side, false, false);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.status, PullStatus::Failed, "{stderr}");
    assert!(stderr.contains("rebase --abort"), "{stderr}");
    assert!(rebase_in_progress(&side.home));
    assert_eq!(abort_count(&side.home), 0);
    assert_eq!(
        std::fs::read(side.home.join("local.txt")).unwrap(),
        b"resolving\n"
    );
}

/// End a recorded rebase of dot in `repo` while Git writes the files `a`, `b` and
/// `c` of its upstream: `a` is new, `b` is gone or old, `c` is old, and HEAD is
/// still on its branch. Git itself is ended, by the filter of `b`.
fn end_while_writing(repo: &Path) {
    git(repo, &["fetch", "-q", "origin"]);
    let head = git_stdout(repo, &["rev-parse", "HEAD"]);
    let onto = git_stdout(repo, &["rev-parse", "origin/HEAD^{commit}"]);
    std::fs::write(
        repo.join(".git/dot-rebase-inflight"),
        format!("{} {}\n", head.trim(), onto.trim()),
    )
    .unwrap();
    std::fs::write(repo.join(".git/info/attributes"), "b filter=stop\n").unwrap();
    let filter = "filter.stop.smudge=kill -TERM $PPID; cat";
    let ended = git_status(repo, &["-c", filter, "rebase", "origin/HEAD"]);
    assert_eq!(ended, None, "Git ends by the signal");
    std::fs::remove_file(repo.join(".git/info/attributes")).unwrap();
    assert!(rebase_in_progress(repo));
    assert_eq!(std::fs::read(repo.join("a")).unwrap(), b"new\n");
    assert_eq!(std::fs::read(repo.join("c")).unwrap(), b"old\n");
    assert_eq!(git_status(repo, &["symbolic-ref", "-q", "HEAD"]), Some(0));
}

/// A client ended like that.
fn ended_side() -> Side {
    let side = Side::new("current");
    for version in [&b"old\n"[..], b"new\n"] {
        for file in ["a", "b", "c"] {
            stage(&side.origin, file, version);
        }
        commit(&side.origin, "files");
        if version == b"old\n" {
            assert_eq!(run(&side, false, false).0.status, PullStatus::Changed);
        }
    }
    end_while_writing(&side.home);
    side
}

#[test]
fn pull_base_goes_on_after_an_update_that_was_ended_while_it_wrote_files() {
    // The leftover passed for a rebase of the user's, and every later run skipped
    // the pull. Git deletes a file before it writes the new one, so one can be
    // gone, or empty.
    for broken in [None, Some("gone"), Some("empty")] {
        let side = ended_side();
        match broken {
            Some("gone") => {
                let _ = std::fs::remove_file(side.home.join("b"));
            }
            Some(_) => std::fs::write(side.home.join("b"), "").unwrap(),
            None => {}
        }
        let (outcome, _, stderr) = run(&side, true, false);
        let stderr = String::from_utf8_lossy(&stderr);
        assert_eq!(outcome.status, PullStatus::Changed, "{broken:?}: {stderr}");
        assert!(stderr.contains("interrupted dot rebase"), "{stderr}");
        assert!(!rebase_in_progress(&side.home));
        assert!(!side.home.join(".git/dot-rebase-inflight").exists());
        for file in ["a", "b", "c"] {
            assert_eq!(std::fs::read(side.home.join(file)).unwrap(), b"new\n");
        }
        assert_eq!(git_stdout(&side.home, &["status", "--porcelain"]), "");
    }
}

#[test]
fn pull_base_keeps_a_commit_made_after_an_update_was_ended_while_it_wrote() {
    // `rebase --abort` would set the branch back to the commit before it. The user
    // commits everything, as cron's warning about local edits says, or only an
    // edit of his own.
    for everything in [true, false] {
        let side = ended_side();
        if !everything {
            git(&side.home, &["checkout", "-q", "HEAD", "--", "a", "b", "c"]);
        }
        stage(&side.home, "base.txt", b"mine\n");
        commit(&side.home, "mine");
        let (outcome, _, stderr) = run(&side, true, false);
        let stderr = String::from_utf8_lossy(&stderr);
        assert_eq!(
            std::fs::read(side.home.join("base.txt")).unwrap(),
            b"mine\n"
        );
        let subjects = git_stdout(&side.home, &["log", "--format=%s", "HEAD"]);
        assert!(
            subjects.lines().any(|subject| subject == "mine"),
            "{subjects}"
        );
        assert!(!rebase_in_progress(&side.home), "{stderr}");
        // All files at once are a change of the same lines as the update's only
        // where Git had not finished; the user's own edit never is.
        if !everything {
            assert_eq!(outcome.status, PullStatus::Changed, "{stderr}");
            assert_eq!(std::fs::read(side.home.join("c")).unwrap(), b"new\n");
        }
    }
}

#[test]
fn pull_base_keeps_every_edit_made_after_an_update_was_ended_while_it_wrote() {
    // An abort would reset these files.
    type Edit = fn(&Side);
    let edits: [(&str, &str, Edit); 7] = [
        ("a file that arrived", "a", |side| {
            stage(&side.home, "a", b"mine\n")
        }),
        ("a file that is to come", "c", |side| {
            stage(&side.home, "c", b"mine\n")
        }),
        ("another file", "base.txt", |side| {
            stage(&side.home, "base.txt", b"mine\n")
        }),
        // Git deletes and empties only files that the update changes.
        ("a deletion", "base.txt", |side| {
            std::fs::remove_file(side.home.join("base.txt")).unwrap()
        }),
        ("an emptied file", "base.txt", |side| {
            stage(&side.home, "base.txt", b"")
        }),
        ("a mode", "a", |side| {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(side.home.join("a"), mode).unwrap();
        }),
        ("a staged version", "c", |side| {
            stage(&side.home, "c", b"staged\n");
            git(&side.home, &["add", "c"]);
            stage(&side.home, "c", b"new\n");
        }),
    ];
    for (label, file, edit) in edits {
        let side = ended_side();
        edit(&side);
        let state = || {
            use std::os::unix::fs::PermissionsExt as _;
            let path = side.home.join(file);
            (
                std::fs::read(&path).ok(),
                path.metadata().ok().map(|meta| meta.permissions().mode()),
                git_stdout(&side.home, &["ls-files", "-s"]),
            )
        };
        let before = state();
        let (outcome, _, stderr) = run(&side, true, false);
        let stderr = String::from_utf8_lossy(&stderr);
        assert_eq!(outcome.status, PullStatus::Failed, "{label}: {stderr}");
        assert!(stderr.contains("rebase --abort"), "{label}: {stderr}");
        assert_eq!(state(), before, "{label}");
        assert_eq!(abort_count(&side.home), 0, "{label}");
    }
}

#[test]
fn pull_base_never_touches_an_edited_file_that_it_would_change() {
    // `rebase --autostash` would leave conflict markers in the live file and
    // the edit in the stash.
    let side = Side::new("current");
    stage(&side.origin, "base.txt", b"origin change\n");
    commit(&side.origin, "origin change");
    std::fs::write(side.home.join("base.txt"), "user edit\n").unwrap();
    let head = git_stdout(&side.home, &["rev-parse", "HEAD"]);
    let (outcome, _stdout, stderr) = run(&side, false, false);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.status, PullStatus::Skipped, "{stderr}");
    assert_eq!(outcome.skip, Some(SkipReason::LocalEdits));
    assert!(
        stderr.contains("changes files with local edits: base.txt; "),
        "{stderr}"
    );
    let live = || std::fs::read_to_string(side.home.join("base.txt")).unwrap();
    assert_eq!(live(), "user edit\n");
    assert_eq!(git_stdout(&side.home, &["rev-parse", "HEAD"]), head);
    assert_eq!(git_stdout(&side.home, &["stash", "list"]), "");

    // Without the edit, the next update goes on.
    std::fs::write(side.home.join("base.txt"), "v1\n").unwrap();
    assert_eq!(run(&side, false, false).0.status, PullStatus::Changed);
    assert_eq!(live(), "origin change\n");
}

#[test]
fn pull_base_replays_commits_beside_an_edit() {
    // The work tree for it has to come from the client's Git directory, not
    // from a repository above the current directory.
    for topology in [Topology::Ordinary, Topology::Separate] {
        let side = Side::new("current");
        diverge_cleanly(&side);
        std::fs::write(side.home.join("base.txt"), "user edit\n").unwrap();
        let (outcome, _stdout, stderr) = run_in(&side, topology, false, false);
        let stderr = String::from_utf8_lossy(&stderr);
        assert_eq!(outcome.status, PullStatus::Changed, "{stderr}");
        assert_eq!(
            git_stdout(&side.home, &["log", "--format=%s"]).trim_end(),
            "local\nadd newfile\nseed"
        );
        let live = |file: &str| std::fs::read_to_string(side.home.join(file)).unwrap();
        assert_eq!(live("newfile.txt"), "from origin\n");
        assert_eq!(live("base.txt"), "user edit\n");
        let trees = git_stdout(&side.home, &["worktree", "list"]);
        assert_eq!(trees.trim_end().lines().count(), 1, "{trees}");
        assert!(!side.home.join(".git/dot-replay").exists());
    }
}

#[test]
fn pull_base_warns_once_per_stranded_state_under_cron() {
    // Cron runs every 30 minutes and mails stderr: a detached HEAD or
    // a user rebase warns once per state there, while interactive
    // runs keep warning every time.
    let side = Side::new("changed");
    git(&side.home, &["checkout", "-q", "--detach"]);
    let warned = |quiet| {
        let (outcome, _stdout, stderr) = run(&side, quiet, false);
        assert_eq!(outcome.status, PullStatus::Skipped);
        assert_eq!(outcome.rc, 0);
        String::from_utf8_lossy(&stderr).contains("detached")
    };
    assert!(warned(true));
    assert!(!warned(true));
    assert!(warned(false));
    assert!(!warned(true));
    // A different detached commit is a new state.
    stage(&side.home, "pinned.txt", b"pinned\n");
    commit(&side.home, "pinned");
    assert!(warned(true));
    assert!(!warned(true));
}

#[test]
fn pull_base_fails_without_pulling_while_the_index_has_unmerged_paths() {
    // After an autostash conflict, HEAD already matches upstream: a
    // later run must not read the conflict markers as `current`, and
    // must never rebase on top of the unmerged index. Cron warns once
    // per state but keeps reporting failed.
    let side = Side::new("current");
    stage(&side.origin, "base.txt", b"origin change\n");
    commit(&side.origin, "origin change");
    stage(&side.home, "base.txt", b"user edit\n");
    // The user's own pull, or that of a Dot that did not look first.
    git(&side.home, &["pull", "-q", "--rebase", "--autostash"]);
    stage(&side.origin, "later.txt", b"later\n");
    commit(&side.origin, "later");
    let head = git_stdout(&side.home, &["rev-parse", "HEAD"]);
    let (outcome, _stdout, stderr) = run(&side, false, false);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.status, PullStatus::Failed, "{stderr}");
    assert_eq!(outcome.rc, 1);
    assert!(stderr.contains("base.txt"), "{stderr}");
    assert!(
        stderr.contains(&format!("git -C {} stash list", side.home.display())),
        "{stderr}"
    );
    assert_eq!(git_stdout(&side.home, &["rev-parse", "HEAD"]), head);
    assert!(!side.home.join("later.txt").exists());
    let cron = |expect_warning: bool| {
        let (outcome, _stdout, stderr) = run(&side, true, false);
        assert_eq!(outcome.status, PullStatus::Failed);
        assert_eq!(outcome.rc, 1);
        // Unlike the warning, the reason comes every time.
        assert_eq!(
            outcome.reason.expect("reason").text,
            "unmerged paths: base.txt"
        );
        assert_eq!(
            String::from_utf8_lossy(&stderr).contains("base.txt"),
            expect_warning,
            "{}",
            String::from_utf8_lossy(&stderr)
        );
    };
    // The interactive warning above already covers this state.
    cron(false);
    // Resolving it resumes pulls.
    git(&side.home, &["checkout", "-q", "HEAD", "--", "base.txt"]);
    assert_eq!(run(&side, true, false).0.status, PullStatus::Changed);
    assert!(side.home.join("later.txt").exists());
}

#[test]
fn pull_base_skips_a_merge_the_user_has_not_committed() {
    // A resolved but uncommitted merge has nothing unmerged, yet a
    // rebase would silently drop `MERGE_HEAD` and with it the merge's
    // second parent. It is the user's operation: warn and skip.
    let side = Side::new("changed");
    git(&side.home, &["checkout", "-q", "-b", "side"]);
    stage(&side.home, "side.txt", b"side\n");
    commit(&side.home, "side");
    git(&side.home, &["checkout", "-q", "-"]);
    git(
        &side.home,
        &["merge", "-q", "--no-ff", "--no-commit", "side"],
    );
    assert!(side.home.join(".git/MERGE_HEAD").exists());
    let (outcome, _stdout, stderr) = run(&side, false, false);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.status, PullStatus::Skipped, "{stderr}");
    assert_eq!(outcome.rc, 0);
    assert!(stderr.contains("merge"), "{stderr}");
    assert!(side.home.join(".git/MERGE_HEAD").exists());
    assert!(!side.home.join("newfile.txt").exists());
}

/// A client where `file` is a link to `target`, which Git skips, while the
/// origin has a new version of the file.
fn linked(file: &str, target: &str) -> Side {
    let side = Side::new("current");
    stage(&side.origin, file, b"old\n");
    commit(&side.origin, "seed the file");
    git(&side.home, &["pull", "-q"]);
    let live = side.home.join(file);
    std::fs::create_dir_all(side.home.join("overlay")).unwrap();
    std::fs::write(side.home.join("overlay/file"), "overlay\n").unwrap();
    std::fs::remove_file(&live).unwrap();
    std::os::unix::fs::symlink(target, &live).unwrap();
    git(&side.home, &["update-index", "--skip-worktree", file]);
    stage(&side.origin, file, b"news\n");
    commit(&side.origin, "news");
    side
}

#[test]
fn pull_base_updates_a_file_under_its_link_and_sets_the_link_again() {
    let ours = "overlay/file";
    let side = linked("base.txt", ours);
    let (outcome, _stdout, stderr) = run_linked(&side, &[("base.txt", ours)]);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.status, PullStatus::Changed, "{stderr}");
    // At once, not only when the overlays are linked: their pulls can take long.
    let live = side.home.join("base.txt");
    assert_eq!(std::fs::read_link(&live).unwrap(), Path::new(ours));
    assert_eq!(git_stdout(&side.home, &["show", "HEAD:base.txt"]), "news\n");
    assert!(git_stdout(&side.home, &["ls-files", "-v", "base.txt"]).starts_with("S "));
}

#[test]
fn pull_base_leaves_a_link_that_is_not_the_recorded_one() {
    // The user can put it there after the links were recorded.
    let side = linked("base.txt", "elsewhere");
    let (outcome, _stdout, _stderr) = run_linked(&side, &[("base.txt", "overlay/file")]);
    assert_eq!(outcome.status, PullStatus::Failed);
    let live = side.home.join("base.txt");
    assert_eq!(std::fs::read_link(&live).unwrap(), Path::new("elsewhere"));
}

#[test]
fn pull_base_takes_the_name_of_a_linked_file_for_no_pattern() {
    // `git checkout -- '[b]ase.txt'` restores `base.txt`, too.
    let (file, ours) = ("[b]ase.txt", "overlay/file");
    let side = linked(file, ours);
    std::fs::write(side.home.join("base.txt"), "mine\n").unwrap();
    let (outcome, _stdout, stderr) = run_linked(&side, &[(file, ours)]);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.status, PullStatus::Changed, "{stderr}");
    let edited = std::fs::read_to_string(side.home.join("base.txt")).unwrap();
    assert_eq!(edited, "mine\n");
}

#[test]
fn pull_base_keeps_the_directory_of_a_linked_file_private() {
    use std::os::unix::fs::PermissionsExt as _;

    let (file, ours) = ("private/deep/file", "../../overlay/file");
    let side = linked(file, ours);
    let dirs = ["private", "private/deep"].map(|dir| side.home.join(dir));
    for dir in &dirs {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // Git removes the directories together with their only file.
    git(&side.origin, &["rm", "-q", file]);
    commit(&side.origin, "remove");
    let (outcome, _stdout, stderr) = run_linked(&side, &[(file, ours)]);
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(outcome.status, PullStatus::Changed, "{stderr}");
    let live = std::fs::read_link(side.home.join(file)).unwrap();
    assert_eq!(live, Path::new(ours));
    for dir in &dirs {
        let mode = dir.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{}", dir.display());
    }
}
