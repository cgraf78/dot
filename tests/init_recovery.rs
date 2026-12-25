//! `dot init` killed at every external step, then recovered.
//!
//! A new machine has no working setup to fall back on, so an interrupted
//! first run must always leave a way forward (the same command again) and,
//! until the checkout is committed, a way back (`--rollback`). Each case kills
//! the real binary just before one of its `git` or `mv` calls. Moves publish
//! every journal line, claim, and file, so those calls bound every step of the
//! transaction. States between two calls (a claim already
//! released, a Git lock left behind) have their own tests beside the owning
//! modules.
#![cfg(unix)]

use dot_test_support::TempDir;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts its calls and kills its caller, `dot`, instead of the chosen one.
const SHIM: &str = r#"#!/bin/sh
count=0
[ ! -f "$KILL_COUNT" ] || read -r count <"$KILL_COUNT"
count=$((count + 1))
echo "$count" >"$KILL_COUNT"
if [ "$count" = "$KILL_AT" ]; then
  kill -KILL "$PPID"
  exit 137
fi
exec "@REAL@" "$@"
"#;

/// Regular files and links by path, without Dot's own state.
type Tree = BTreeMap<PathBuf, String>;

struct World {
    dir: TempDir,
    home: PathBuf,
    origin: String,
}

impl World {
    /// A user with one file the repository replaces, one directory in the
    /// place of a repository file, and one file the repository does not know.
    fn new(source: &Path) -> Self {
        let dir = TempDir::new_exec("init-recovery").expect("temp dir");
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("tool")).expect("home");
        std::fs::write(home.join(".testrc"), "user\n").expect("user file");
        std::fs::write(home.join("tool/note"), "user note\n").expect("user file");
        std::fs::write(home.join(".mine"), "mine\n").expect("user file");
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).expect("shim dir");
        std::fs::create_dir(dir.path().join("tmp")).expect("temp root");
        for tool in ["git", "mv"] {
            let real = dot_test_support::real_tool(tool);
            let body = SHIM.replace("@REAL@", real.to_str().expect("tool path"));
            dot_test_support::publish_fixture_script(&bin.join(tool), &body).expect("shim");
        }
        Self {
            origin: format!("file://{}", source.display()),
            home,
            dir,
        }
    }

    fn count_file(&self) -> PathBuf {
        self.dir.path().join("count")
    }

    /// Run `dot init`, killed at call `at` unless that is empty.
    fn init(&self, args: &[&str], at: &str) -> Output {
        let _ = std::fs::remove_file(self.count_file());
        let mut path = self.dir.path().join("bin").into_os_string();
        path.push(":");
        path.push(dot_test_support::system_path());
        Command::new(env!("CARGO_BIN_EXE_dot"))
            .arg("init")
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", path)
            // A killed run cannot remove its temporary files.
            .env("TMPDIR", self.dir.path().join("tmp"))
            .env("DOT_INIT_SKIP_PROVIDER", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("KILL_COUNT", self.count_file())
            .env("KILL_AT", at)
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .output()
            .expect("run dot init")
    }

    fn install(&self, at: &str) -> Output {
        self.init(&["--yes", "--branch", "main", &self.origin], at)
    }

    fn calls(&self) -> usize {
        std::fs::read_to_string(self.count_file())
            .expect("call count")
            .trim()
            .parse()
            .expect("call count")
    }

    /// What is wrong with the originals of the files a run replaced. The
    /// tree does not show them, and nothing else keeps a copy.
    fn lost_originals(&self) -> Vec<String> {
        let runs: Vec<PathBuf> = std::fs::read_dir(self.home.join(".dot-backup"))
            .into_iter()
            .flatten()
            .map(|entry| entry.expect("backup entry").path())
            .collect();
        [(".testrc", "user\n"), ("tool/note", "user note\n")]
            .into_iter()
            .filter(|(path, body)| {
                !runs.iter().any(|run| {
                    std::fs::read_to_string(run.join(path)).is_ok_and(|got| got == *body)
                })
            })
            .map(|(path, _)| format!("the backup lost {path}"))
            .collect()
    }

    /// What is wrong after a recovery that printed `output` and should have
    /// left `wanted`, with the originals in the backup if `replaced`.
    fn problems(
        &self,
        output: &Output,
        wanted: &Tree,
        replaced: bool,
    ) -> impl Iterator<Item = String> {
        let tree = self.tree();
        let mut problems = Vec::new();
        if !output.status.success() {
            problems.push(format!("refused: {}", describe(output)));
        } else if tree != *wanted {
            problems.push(format!("left {tree:?}"));
        } else if replaced {
            problems = self.lost_originals();
        }
        problems.into_iter()
    }

    fn tree(&self) -> Tree {
        let mut tree = Tree::new();
        let mut pending = vec![self.home.clone()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir).expect("read tree") {
                let path = entry.expect("tree entry").path();
                let relative = path.strip_prefix(&self.home).expect("home path").to_owned();
                if [".dotfiles", ".local", ".dot-backup", ".cache"]
                    .iter()
                    .any(|own| relative == Path::new(own))
                {
                    continue;
                }
                let kind = path.symlink_metadata().expect("tree entry").file_type();
                if kind.is_symlink() {
                    let target = std::fs::read_link(&path).expect("link");
                    tree.insert(relative, format!("-> {}", target.display()));
                } else if kind.is_dir() {
                    // Named even when empty: a leftover stage has no files.
                    tree.insert(relative, "directory".to_owned());
                    pending.push(path);
                } else {
                    let body = std::fs::read_to_string(&path).expect("tree file");
                    tree.insert(relative, body);
                }
            }
        }
        tree
    }
}

fn source_repository(dir: &Path) -> PathBuf {
    let work = dir.join("work");
    std::fs::create_dir_all(work.join("dir")).expect("work tree");
    std::fs::write(work.join(".testrc"), "repo\n").expect("source file");
    std::fs::write(work.join("tool"), "repo tool\n").expect("source file");
    std::fs::write(work.join("dir/new"), "new\n").expect("source file");
    let bare = dir.join("origin.git");
    for args in [
        vec!["init", "-q", "-b", "main", "."],
        vec!["add", "-A", "."],
        vec![
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "one",
        ],
        vec!["clone", "-q", "--bare", ".", bare.to_str().expect("path")],
    ] {
        let status = dot_test_support::git()
            .args(&args)
            .current_dir(&work)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }
    bare
}

fn describe(output: &Output) -> String {
    format!(
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

/// Kill one run at `at`, then recover it both ways. Returns what went wrong.
fn check(source: &Path, at: &str, before: &Tree, after: &Tree) -> Vec<String> {
    let mut problems = Vec::new();
    let mut report = |mode: &str, output: &Output, world: &World, wanted: &Tree| {
        let found = world.problems(output, wanted, wanted == after);
        problems.extend(found.map(|problem| format!("call {at}, {mode} {problem}")));
    };

    let world = World::new(source);
    world.install(at);
    let output = world.install("");
    report("resume", &output, &world, after);

    let world = World::new(source);
    world.install(at);
    let output = world.init(&["--rollback"], "");
    let text = String::from_utf8_lossy(&output.stderr);
    if text.contains("checkout is committed") {
        // The user's files are replaced for good; only forward is left.
        let output = world.install("");
        report("resume after commit", &output, &world, after);
    } else if text.contains("no recoverable transaction") && world.tree() == *before {
        // Killed before anything changed.
    } else {
        report("rollback", &output, &world, before);
    }
    problems
}

/// Run `check` for every point on a few threads and fail with all problems.
/// Each case is a few short processes that mostly wait for each other.
fn check_all(points: &[usize], check: impl Fn(usize) -> Vec<String> + Sync) {
    let next = AtomicUsize::new(0);
    let problems = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(at) = points.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let found = check(*at);
                    problems.lock().expect("problems").extend(found);
                }
            });
        }
    });
    let problems = problems.into_inner().expect("problems");
    assert!(
        problems.is_empty(),
        "{} problems after {} interruptions:\n{}",
        problems.len(),
        points.len(),
        problems.join("\n")
    );
}

/// The calls to interrupt. The states are the same everywhere, but macOS
/// starts processes much more slowly; a spread of points there still proves
/// its own `mv` spelling.
fn points(calls: usize) -> Vec<usize> {
    let stride = if cfg!(target_os = "macos") { 5 } else { 1 };
    (1..=calls).step_by(stride).collect()
}

/// A repository, the user's home before it, and the home after it.
fn reference() -> (TempDir, PathBuf, Tree, Tree, usize) {
    let dir = TempDir::new("init-recovery-origin").expect("temp dir");
    let source = source_repository(dir.path());
    let world = World::new(&source);
    let before = world.tree();
    let output = world.install("");
    assert!(output.status.success(), "{}", describe(&output));
    let after = world.tree();
    assert_ne!(before, after);
    assert_eq!(world.lost_originals(), [""; 0]);
    let calls = world.calls();
    assert!(calls > 20, "only {calls} external calls: is the shim used?");
    (dir, source, before, after, calls)
}

#[test]
fn every_interrupted_step_can_resume_and_roll_back() {
    let (_dir, source, before, after, calls) = reference();
    check_all(&points(calls), |at| {
        check(&source, &at.to_string(), &before, &after)
    });
}

/// A backup that changed is not restored over anything, and the refusal says
/// which one, because only the user can decide what to keep.
#[test]
fn a_refused_restore_names_the_path() {
    let (_dir, source, _, _, calls) = reference();
    // Halfway the conflicts are in the backup and the checkout is not
    // committed; the search only guards against that moving a little.
    let refused = (calls / 2..=calls).find_map(|at| {
        let world = World::new(&source);
        world.install(&at.to_string());
        let run = std::fs::read_dir(world.home.join(".dot-backup"))
            .ok()?
            .next()?
            .expect("backup entry")
            .path();
        std::fs::write(run.join(".testrc"), "edited\n").ok()?;
        let output = world.init(&["--rollback"], "");
        let text = String::from_utf8_lossy(&output.stderr).into_owned();
        let path = run.join(".testrc");
        let kept = std::fs::read_to_string(&path).ok();
        (!text.contains("checkout is committed")).then_some((output.status, text, path, kept))
    });
    let (status, text, path, kept) = refused.expect("a run that can roll back");
    assert_eq!(status.code(), Some(1), "{text}");
    assert!(text.contains(&path.display().to_string()), "{text}");
    assert_eq!(kept.as_deref(), Some("edited\n"));
}

/// A rollback can be interrupted too. Whatever it left, running it again
/// finishes it, and a new `dot init` finishes it and starts over.
#[test]
fn every_interrupted_rollback_can_finish_or_start_over() {
    let (_dir, source, before, after, calls) = reference();
    // The last call before the checkout is committed leaves the most to undo.
    let mut last = calls;
    let rollback_calls = loop {
        let world = World::new(&source);
        world.install(&last.to_string());
        if world.init(&["--rollback"], "").status.success() {
            break world.calls();
        }
        last -= 1;
        assert!(last > 0, "no interrupted run can roll back");
    };
    assert!(
        rollback_calls > 5,
        "only {rollback_calls} calls to interrupt"
    );
    let last = last.to_string();
    check_all(&points(rollback_calls), |at| {
        let mut problems = Vec::new();
        for (mode, wanted) in [("finish", &before), ("start over", &after)] {
            let world = World::new(&source);
            world.install(&last);
            world.init(&["--rollback"], &at.to_string());
            let output = if mode == "finish" {
                world.init(&["--rollback"], "")
            } else {
                world.install("")
            };
            let found = world.problems(&output, wanted, *wanted == after);
            problems.extend(found.map(|problem| format!("call {at}, {mode} {problem}")));
        }
        problems
    });
}
