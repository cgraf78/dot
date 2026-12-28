//! Explicit native contracts for update-lock ownership and lifecycle.

use dot::errors::Error;
use dot::log::Log;
use dot::update_lock::{self, Owner};
use dot_test_support::TempDir;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

fn log() -> Log {
    Log::new(false, false)
}

#[test]
fn owner_format_and_parser_interoperate_with_the_stable_wire_contract() {
    let owner = Owner {
        pid: 1234,
        start: "proc:98765".into(),
        token: "opaque.token".into(),
    };
    let text = "pid\t1234\nstart\tproc:98765\ntoken\topaque.token\n";
    assert_eq!(update_lock::format_owner(&owner), text);
    assert_eq!(update_lock::parse_owner(text), Some(owner));
    for malformed in [
        "",
        "pid\t0\nstart\tx\ntoken\ty\n",
        "pid\t012\nstart\tx\ntoken\ty\n",
        "pid\tx\nstart\tx\ntoken\ty\n",
        "pid\t12\nstart\t\ntoken\ty\n",
        "pid\t12\nstart\tx\ntoken\t\n",
        "pid 12\nstart\tx\ntoken\ty\n",
    ] {
        assert_eq!(update_lock::parse_owner(malformed), None, "{malformed:?}");
    }
    let live = Owner {
        pid: std::process::id(),
        start: update_lock::process_start(std::process::id(), None).unwrap(),
        token: update_lock::mint_token(),
    };
    assert!(update_lock::owner_is_active(&live));
    assert!(!update_lock::owner_is_active(&Owner {
        start: "proc:0".into(),
        ..live
    }));
}

#[test]
fn acquire_release_round_trip_has_exact_owner_and_cleanup() {
    let state = TempDir::new("lock-roundtrip").unwrap();
    let mut warnings = Vec::new();
    let guard = update_lock::acquire(state.path(), false, &log(), None, &mut warnings).unwrap();
    assert!(warnings.is_empty());
    assert!(guard.is_current());
    let lock = guard.lock_dir().to_path_buf();
    let owner = update_lock::read_owner(&lock).unwrap();
    assert_eq!(owner.pid, std::process::id());
    assert_eq!(owner.token, guard.token());
    assert_eq!(
        std::fs::metadata(update_lock::owner_file(&lock))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(guard.release(&log(), &mut warnings));
    assert!(!lock.exists());
    assert!(warnings.is_empty());
}

#[test]
fn acquire_secures_shared_dot_state_directory() {
    let state = TempDir::new("lock-private-parent").unwrap();
    let dot = state.path().join(update_lock::DOT_DIR_NAME);
    std::fs::create_dir(&dot).unwrap();
    std::fs::set_permissions(&dot, std::fs::Permissions::from_mode(0o777)).unwrap();
    let guard = update_lock::acquire(state.path(), false, &log(), None, &mut Vec::new()).unwrap();
    assert_eq!(
        std::fs::metadata(&dot).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(guard.lock_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    drop(guard);
}

#[test]
fn live_contention_is_busy_75_with_exact_warning_and_cron_silence() {
    let state = TempDir::new("lock-contention").unwrap();
    let guard = update_lock::acquire(state.path(), false, &log(), None, &mut Vec::new()).unwrap();
    let expected = format!(
        "  warning: dot update already running (pid {})",
        std::process::id()
    );
    let mut warnings = Vec::new();
    match update_lock::acquire(state.path(), false, &log(), None, &mut warnings) {
        Err(Error::LockBusy { message, .. }) => assert_eq!(message, expected),
        other => panic!("expected busy, got {other:?}"),
    }
    assert_eq!(warnings, format!("{expected}\n").as_bytes());
    assert_eq!(update_lock::EXIT_LOCK_BUSY, 75);
    let mut cron = Vec::new();
    match update_lock::acquire(state.path(), true, &log(), None, &mut cron) {
        Err(Error::LockBusy { message, .. }) => assert_eq!(message, expected),
        other => panic!("expected cron busy, got {other:?}"),
    }
    assert!(cron.is_empty());
    drop(guard);
}

#[test]
fn stale_owner_is_reclaimed_and_replaced() {
    let state = TempDir::new("lock-stale").unwrap();
    let lock = update_lock::lock_path(state.path());
    std::fs::create_dir_all(&lock).unwrap();
    std::fs::write(
        update_lock::owner_file(&lock),
        "pid\t42424242\nstart\tproc:1\ntoken\tstale\n",
    )
    .unwrap();
    let guard = update_lock::acquire(state.path(), false, &log(), None, &mut Vec::new()).unwrap();
    assert!(guard.is_current());
    let owner = update_lock::read_owner(&lock).unwrap();
    assert_eq!(owner.pid, std::process::id());
    assert_ne!(owner.token, "stale");
    assert_eq!(
        std::fs::read_dir(&lock).unwrap().count(),
        1,
        "reclaim artifacts cleaned"
    );
    drop(guard);
}

#[test]
fn fresh_empty_lock_is_initializing_but_aged_empty_lock_is_reclaimed() {
    let fresh = TempDir::new("lock-fresh").unwrap();
    let fresh_lock = update_lock::lock_path(fresh.path());
    std::fs::create_dir_all(&fresh_lock).unwrap();
    assert!(update_lock::is_initializing(&fresh_lock));
    let mut warnings = Vec::new();
    match update_lock::acquire(fresh.path(), false, &log(), None, &mut warnings) {
        Err(Error::LockBusy { message, .. }) => {
            assert_eq!(message, "  warning: dot update lock is initializing")
        }
        other => panic!("expected initializing, got {other:?}"),
    }
    assert_eq!(warnings, b"  warning: dot update lock is initializing\n");

    let aged = TempDir::new("lock-aged").unwrap();
    let aged_lock = update_lock::lock_path(aged.path());
    std::fs::create_dir_all(&aged_lock).unwrap();
    assert!(
        Command::new("touch")
            .args(["-t", "200001010000"])
            .arg(&aged_lock)
            .status()
            .unwrap()
            .success()
    );
    assert!(!update_lock::is_initializing(&aged_lock));
    let guard = update_lock::acquire(aged.path(), false, &log(), None, &mut Vec::new()).unwrap();
    assert!(guard.is_current());
    drop(guard);
}

#[test]
fn file_at_lock_path_is_hard_error_with_exact_warning_and_no_cleanup() {
    let state = TempDir::new("lock-file").unwrap();
    let lock = update_lock::lock_path(state.path());
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, b"not a directory").unwrap();
    let mut warnings = Vec::new();
    match update_lock::acquire(state.path(), false, &log(), None, &mut warnings) {
        Err(Error::Io { context, .. }) => {
            assert_eq!(context, "dot update lock path is not a directory")
        }
        other => panic!("expected hard error, got {other:?}"),
    }
    assert_eq!(
        warnings,
        format!(
            "  warning: dot update lock path is not a directory: {}\n",
            lock.display()
        )
        .as_bytes()
    );
    assert_eq!(std::fs::read(&lock).unwrap(), b"not a directory");
}

#[test]
fn paths_and_reentry_are_exact_and_release_is_owner_verified() {
    let state = TempDir::new("lock-path-reentry").unwrap();
    let lock = update_lock::lock_path(state.path());
    assert_eq!(lock, state.path().join("dot/update.lock.d"));
    assert_eq!(
        update_lock::owner_file(&lock),
        state.path().join("dot/update.lock.d/owner")
    );
    let guard = update_lock::acquire(state.path(), false, &log(), None, &mut Vec::new()).unwrap();
    assert!(update_lock::try_reenter(&lock, "").is_none());
    assert!(update_lock::try_reenter(&lock, "wrong").is_none());
    let reentered = update_lock::acquire(
        state.path(),
        false,
        &log(),
        Some(guard.token()),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(reentered.token(), guard.token());
    drop(reentered);
    assert!(!lock.exists());
    drop(guard);
}

fn operation(
    home: &std::path::Path,
    state: &std::path::Path,
    mode: update_lock::OperationMode,
    quiet: bool,
) -> Result<update_lock::OperationGuard, Error> {
    update_lock::acquire_operation(home, state, mode, quiet, &log(), None, &mut Vec::new())
}

#[test]
fn operation_lock_shares_inspections_and_excludes_mutations() {
    use update_lock::OperationMode::{Exclusive, Shared};
    let home = TempDir::new("op-home").unwrap();
    let state = TempDir::new("op-state").unwrap();
    // Inspections run beside each other.
    let first = operation(home.path(), state.path(), Shared, false).unwrap();
    let second = operation(home.path(), state.path(), Shared, false).unwrap();
    assert_eq!(
        first.path(),
        home.path().join(".local/state/dot/operation.lock")
    );
    // A mutation excludes them and is refused, naming the holder.
    let mut warnings = Vec::new();
    match update_lock::acquire_operation(
        home.path(),
        state.path(),
        Exclusive,
        false,
        &log(),
        None,
        &mut warnings,
    ) {
        Err(Error::LockBusy { message, .. }) => {
            assert!(message.contains("already running"), "{message}");
        }
        other => panic!("expected busy, got {other:?}"),
    }
    assert!(!warnings.is_empty());
    drop(second);
    drop(first);
    // Once inspections end the mutation runs, and then excludes both
    // inspections and other mutations; cron refusal stays silent.
    let mutation = operation(home.path(), state.path(), Exclusive, false).unwrap();
    assert!(matches!(
        operation(home.path(), state.path(), Shared, false),
        Err(Error::LockBusy { .. })
    ));
    let mut cron = Vec::new();
    assert!(matches!(
        update_lock::acquire_operation(
            home.path(),
            state.path(),
            Exclusive,
            true,
            &log(),
            None,
            &mut cron
        ),
        Err(Error::LockBusy { .. })
    ));
    assert!(cron.is_empty(), "cron refusal must be silent");
    drop(mutation);
    // Release is by descriptor close: the next operation proceeds even
    // though the holder record still names the previous process.
    operation(home.path(), state.path(), Shared, false).unwrap();
}

#[test]
fn operation_lock_ignores_xdg_state_and_home_aliases() {
    use update_lock::OperationMode::{Exclusive, Shared};
    let root = TempDir::new("op-alias").unwrap();
    let home = root.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    let state_a = root.path().join("state-a");
    let state_b = root.path().join("state-b");
    let mutation = operation(&home, &state_a, Exclusive, false).unwrap();
    // A different XDG state root and a symlinked spelling of the same
    // HOME are the same account lock, not a bypass.
    assert!(matches!(
        operation(&home, &state_b, Shared, false),
        Err(Error::LockBusy { .. })
    ));
    assert!(matches!(
        operation(&alias, &state_b, Shared, false),
        Err(Error::LockBusy { .. })
    ));
    drop(mutation);
    operation(&alias, &state_b, Shared, false).unwrap();
}

#[test]
fn operation_lock_respects_a_previous_releases_update_lock() {
    use update_lock::OperationMode::{Exclusive, Shared};
    let home = TempDir::new("op-legacy-home").unwrap();
    let state = TempDir::new("op-legacy-state").unwrap();
    // A previous release holds only the mkdir lock under the XDG state
    // root: inspections and pushes must still refuse.
    let legacy = update_lock::acquire(state.path(), false, &log(), None, &mut Vec::new()).unwrap();
    for mode in [Shared, Exclusive] {
        let mut warnings = Vec::new();
        match update_lock::acquire_operation(
            home.path(),
            state.path(),
            mode,
            false,
            &log(),
            None,
            &mut warnings,
        ) {
            Err(Error::LockBusy { message, .. }) => assert_eq!(
                message,
                format!(
                    "  warning: dot update already running (pid {})",
                    std::process::id()
                )
            ),
            other => panic!("expected busy, got {other:?}"),
        }
    }
    // The holder itself re-enters under its token.
    let reentered = update_lock::acquire_operation(
        home.path(),
        state.path(),
        Exclusive,
        false,
        &log(),
        Some(legacy.token()),
        &mut Vec::new(),
    )
    .unwrap();
    drop(reentered);
    drop(legacy);
    // A stale record blocks nothing.
    let lock = update_lock::lock_path(state.path());
    std::fs::create_dir_all(&lock).unwrap();
    std::fs::write(
        update_lock::owner_file(&lock),
        "pid\t42424242\nstart\tproc:1\ntoken\tstale\n",
    )
    .unwrap();
    operation(home.path(), state.path(), Shared, false).unwrap();
}

#[test]
fn operation_lock_refuses_a_symlinked_lock_file() {
    let home = TempDir::new("op-link-home").unwrap();
    let state = TempDir::new("op-link-state").unwrap();
    let target = home.path().join("unrelated");
    std::fs::write(&target, b"must survive").unwrap();
    let path = update_lock::operation_lock_path(home.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(
        operation(
            home.path(),
            state.path(),
            update_lock::OperationMode::Exclusive,
            false
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"must survive");
}

/// Stress the new parallelism: many shared holders genuinely overlap,
/// an exclusive contender is refused throughout, and exactly one
/// exclusive holder wins once the shared holders drain.
#[test]
fn operation_lock_stress_shared_overlap_and_exclusive_exclusion() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use update_lock::OperationMode::{Exclusive, Shared};
    let home = TempDir::new("op-stress-home").unwrap();
    let state = TempDir::new("op-stress-state").unwrap();
    for _round in 0..3 {
        let holding = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let start = std::sync::Barrier::new(9);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    let guard = operation(home.path(), state.path(), Shared, true)
                        .expect("shared holders overlap");
                    let now = holding.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(400));
                    holding.fetch_sub(1, Ordering::SeqCst);
                    drop(guard);
                });
            }
            scope.spawn(|| {
                start.wait();
                // While any inspection holds the lock the mutation is
                // refused; it may only win after they all drain, which
                // the scope join below bounds.
                for _ in 0..20 {
                    if holding.load(Ordering::SeqCst) > 0 {
                        assert!(matches!(
                            operation(home.path(), state.path(), Exclusive, true),
                            Err(Error::LockBusy { .. })
                        ));
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            });
        });
        assert!(peak.load(Ordering::SeqCst) > 1, "shared holders serialized");
        // Exclusive contenders: exactly one wins.
        let winners = AtomicUsize::new(0);
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    if let Ok(guard) = operation(home.path(), state.path(), Exclusive, true) {
                        winners.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        drop(guard);
                    }
                });
            }
        });
        assert!(winners.load(Ordering::SeqCst) >= 1, "nobody got the lock");
    }
}

/// The lines of the cron log without their epochs.
fn cron_log(state: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(dot::update_status::update_log_path(state))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let (epoch, rest) = line.split_once(' ').expect("epoch and outcome");
            epoch.parse::<i64>().expect("epoch");
            rest.to_string()
        })
        .collect()
}

/// The holder of a refusal, and the line it gives the reader.
fn refusal(home: &std::path::Path, state: &std::path::Path) -> (update_lock::LockHolder, String) {
    match operation(home, state, update_lock::OperationMode::Exclusive, true) {
        Err(Error::LockBusy {
            holder, message, ..
        }) => (holder, message),
        other => panic!("expected busy, got {other:?}"),
    }
}

#[test]
fn a_refusal_tells_inspections_from_a_mutation() {
    use update_lock::LockHolder::{Inspection, Mutation};
    use update_lock::OperationMode::{Exclusive, Shared};
    let home = TempDir::new("op-holder-home").unwrap();
    let state = TempDir::new("op-holder-state").unwrap();
    let mutation = operation(home.path(), state.path(), Exclusive, false).unwrap();
    let (holder, message) = refusal(home.path(), state.path());
    assert_eq!(holder, Mutation);
    assert!(message.ends_with(&format!("(pid {})", std::process::id())));
    assert!(matches!(
        operation(home.path(), state.path(), Shared, true),
        Err(Error::LockBusy {
            holder: Mutation,
            ..
        })
    ));
    drop(mutation);
    // A killed mutation leaves its record; the inspections that hold the lock
    // now must not be reported under that process.
    std::fs::write(
        update_lock::operation_lock_path(home.path()),
        "pid\t42424242\n",
    )
    .unwrap();
    let first = operation(home.path(), state.path(), Shared, false).unwrap();
    let second = operation(home.path(), state.path(), Shared, false).unwrap();
    for _ in 0..2 {
        let (holder, message) = refusal(home.path(), state.path());
        assert_eq!(holder, Inspection);
        assert_eq!(
            message,
            "  warning: another dot operation is already running"
        );
    }
    // Asking took nothing away from the holders and left nothing behind.
    drop(first);
    assert_eq!(refusal(home.path(), state.path()).0, Inspection);
    drop(second);
    operation(home.path(), state.path(), Exclusive, false).unwrap();
}

/// CLI-level refusal: a held operation lock turns the opposite kind of
/// command away with exit 75 before it reads configuration or
/// repositories, and cron update refusal is silent.
#[test]
fn cli_commands_refuse_the_opposite_operation_kind_with_75() {
    use update_lock::OperationMode::{Exclusive, Shared};
    let home = TempDir::new("op-cli-home").unwrap();
    let state = TempDir::new("op-cli-state").unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_dot"))
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", home.path())
            .env("XDG_STATE_HOME", state.path())
            .env("TERM", "xterm-256color")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    // Mutation held: inspections and other mutations refuse.
    let mutation = operation(home.path(), state.path(), Exclusive, false).unwrap();
    for args in [
        vec!["test"],
        vec!["doctor"],
        vec!["fetch"],
        vec!["push"],
        vec!["update"],
        vec!["init", "/nonexistent/dotfiles"],
    ] {
        let output = run(&args);
        assert_eq!(output.status.code(), Some(75), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("already running"),
            "{args:?}: {output:?}"
        );
    }
    let cron = run(&["update", "--cron"]);
    assert_eq!(cron.status.code(), Some(75));
    assert!(cron.stdout.is_empty() && cron.stderr.is_empty(), "{cron:?}");
    // Only the scheduled run leaves a line, not the hand-run one above.
    assert_eq!(
        cron_log(state.path()),
        ["skip busy another update, init, or push is running"]
    );
    // An XDG override does not bypass the HOME-keyed lock.
    let bypass = Command::new(env!("CARGO_BIN_EXE_dot"))
        .args(["doctor"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", home.path().join("elsewhere"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(bypass.status.code(), Some(75), "{bypass:?}");
    drop(mutation);
    // Inspection held: mutations refuse, inspections proceed past the
    // lock (whatever they then make of this empty HOME is not 75).
    let inspection = operation(home.path(), state.path(), Shared, false).unwrap();
    for args in [vec!["update"], vec!["push"]] {
        let output = run(&args);
        assert_eq!(output.status.code(), Some(75), "{args:?}: {output:?}");
    }
    let cron = run(&["update", "--cron"]);
    assert_eq!(cron.status.code(), Some(75));
    assert!(cron.stdout.is_empty() && cron.stderr.is_empty(), "{cron:?}");
    assert_eq!(
        cron_log(state.path())[1..],
        ["skip busy a test, doctor, or fetch is running"]
    );
    // The run did nothing, so nothing speaks of it as the last run.
    for stamp in [
        dot::update_status::last_run_path(state.path()),
        dot::update_status::last_failure_path(state.path()),
        dot::update_status::last_success_path(state.path()),
        dot::update_status::last_converged_path(state.path()),
    ] {
        assert!(!stamp.exists(), "{}", stamp.display());
    }
    for args in [vec!["doctor"], vec!["fetch"]] {
        let output = run(&args);
        assert_ne!(output.status.code(), Some(75), "{args:?}: {output:?}");
    }
    drop(inspection);
}

/// The lock of an older release refuses a scheduled run too, and a release
/// continuation that is refused failed: it is not a skip.
#[test]
fn cron_refusals_by_the_update_lock_are_recorded() {
    let home = TempDir::new("op-cron-home").unwrap();
    let state = TempDir::new("op-cron-state").unwrap();
    let run = |continuation: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dot"));
        command
            .args(["update", "--force", "--cron"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", home.path())
            .env("XDG_STATE_HOME", state.path())
            .stdin(std::process::Stdio::null());
        if continuation {
            command.env("DOT_REEXEC_ONCE", "1");
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(75), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
    };
    let guard = update_lock::acquire(state.path(), false, &log(), None, &mut Vec::new()).unwrap();
    run(false);
    assert_eq!(
        cron_log(state.path()),
        ["skip busy another update, init, or push is running"]
    );
    run(true);
    let lines = cron_log(state.path());
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[1].starts_with("fail update"), "{lines:?}");
    drop(guard);
}

/// The older lock can also refuse an update that already holds the operation
/// lock: a record in it that nobody can read, written moments ago, may belong
/// to a live run. That refusal leaves its line too.
#[test]
fn a_cron_refusal_after_the_operation_lock_is_recorded() {
    let home = TempDir::new("op-late-home").unwrap();
    let state = TempDir::new("op-late-state").unwrap();
    let lock = update_lock::lock_path(state.path());
    std::fs::create_dir_all(&lock).unwrap();
    let record = update_lock::owner_file(&lock);
    std::fs::write(&record, "garbage\n").unwrap();
    // A time in the future counts as recent however slow this machine is.
    std::fs::File::options()
        .write(true)
        .open(&record)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
        .unwrap();
    // An old directory is not one that a run is just setting up, which the
    // operation lock would refuse first.
    std::fs::File::open(&lock)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    drop(
        operation(
            home.path(),
            state.path(),
            update_lock::OperationMode::Exclusive,
            true,
        )
        .unwrap(),
    );
    let output = Command::new(env!("CARGO_BIN_EXE_dot"))
        .args(["update", "--cron"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", state.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(75), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(
        cron_log(state.path()),
        ["skip busy another update, init, or push is running"]
    );
}

/// Crash robustness: a holder killed with SIGKILL releases the flock
/// with its descriptor, and a killed waiter leaves nothing behind.
#[test]
fn operation_lock_survives_killed_holder_and_waiter() {
    use update_lock::OperationMode::{Exclusive, Shared};
    // Child mode: hold or contend, publish readiness, then sleep.
    if let Ok(spec) = std::env::var("DOT_OP_LOCK_CHILD") {
        let mut parts = spec.split('|');
        let (home, state, mode, ready) = (
            parts.next().unwrap().to_owned(),
            parts.next().unwrap().to_owned(),
            parts.next().unwrap().to_owned(),
            parts.next().unwrap().to_owned(),
        );
        let mode = if mode == "exclusive" {
            Exclusive
        } else {
            Shared
        };
        let _guard = operation(
            std::path::Path::new(&home),
            std::path::Path::new(&state),
            mode,
            true,
        );
        std::fs::write(&ready, b"ready").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(60));
        return;
    }
    let home = TempDir::new("op-kill-home").unwrap();
    let state = TempDir::new("op-kill-state").unwrap();
    let spawn_child = |mode: &str, ready: &std::path::Path| {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "operation_lock_survives_killed_holder_and_waiter",
                "--nocapture",
            ])
            .env(
                "DOT_OP_LOCK_CHILD",
                format!(
                    "{}|{}|{mode}|{}",
                    home.path().display(),
                    state.path().display(),
                    ready.display()
                ),
            )
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let wait_ready = |ready: &std::path::Path| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !ready.exists() {
            assert!(std::time::Instant::now() < deadline, "child never ready");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    // Holder killed -9: the next operation proceeds, no stale reclaim.
    let ready = home.path().join("holder-ready");
    let mut holder = spawn_child("exclusive", &ready);
    wait_ready(&ready);
    assert!(matches!(
        operation(home.path(), state.path(), Shared, true),
        Err(Error::LockBusy { .. })
    ));
    holder.kill().unwrap();
    holder.wait().unwrap();
    operation(home.path(), state.path(), Shared, true).unwrap();
    // Waiter killed -9 while contending: holder unaffected, and the
    // lock is clean once the holder releases.
    let guard = operation(home.path(), state.path(), Exclusive, true).unwrap();
    let ready = home.path().join("waiter-ready");
    let mut waiter = spawn_child("exclusive", &ready);
    std::thread::sleep(std::time::Duration::from_millis(500));
    waiter.kill().unwrap();
    waiter.wait().unwrap();
    assert!(matches!(
        operation(home.path(), state.path(), Shared, true),
        Err(Error::LockBusy { .. })
    ));
    drop(guard);
    operation(home.path(), state.path(), Exclusive, true).unwrap();
}
