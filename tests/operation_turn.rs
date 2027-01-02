//! Whose turn it is on one account, proven with real processes: an update
//! gets in between inspections that follow each other, inspections queue
//! behind it, and nothing that a running operation started waits for it.
//!
//! No case measures how fast something is. "At once" is shown by leaving the
//! real limits of ten and fifteen minutes in place: a command that queued by
//! mistake would run into this file's own deadline.
#[path = "support/test_fixture.rs"]
mod fixture;

use fixture::{Fixture, success};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Longest that a gated suite or hook waits for its gate, so that a failed
/// case leaves nothing running for long.
const GATE_SECONDS: u32 = 100;

/// Wait for a condition. The bound only ends a case that is broken, so it is
/// far beyond what a busy machine needs.
fn poll(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !condition() {
        assert!(Instant::now() < deadline, "the condition never came");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One account with a suite and an update hook that a case controls by files.
struct Account {
    fixture: Fixture,
}

impl Account {
    fn new() -> Self {
        let fixture = Fixture::new();
        let ext = fixture.home.join("ext");
        // Hooks run through the program's own shell runtime.
        let runtime = concat!(env!("CARGO_MANIFEST_DIR"), "/lib");
        let copied = Command::new("cp")
            .args(["-R", runtime])
            .arg(&fixture.root)
            .status()
            .unwrap();
        assert!(copied.success());
        fs::create_dir_all(ext.join("pre-sync.d")).unwrap();
        fs::create_dir_all(fixture.home.join(".config/dot")).unwrap();
        for dir in [ext.clone(), ext.join("pre-sync.d")] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            fixture.home.join(".config/dot/config"),
            "version=1\nextension_api=1\nextensions_dir=$HOME/ext\ndependency_provider=none\n",
        )
        .unwrap();
        Self { fixture }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.fixture.scope.path().join(name)
    }

    fn state(&self, name: &str) -> PathBuf {
        self.fixture.home.join(".local/state/dot").join(name)
    }

    /// What every update does once it has the lock.
    fn on_update(&self, body: &str) {
        let hook = self.fixture.home.join("ext/pre-sync.d/10-case.sh");
        fs::write(&hook, format!("prepare() {{\n{body}\n}}\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn suite(&self, name: &str, body: &str) {
        self.fixture.suite(
            name,
            &format!("{body}\nprintf 'complete\\t1\\t0\\n' >\"$DOT_TEST_RESULT_FILE\""),
        );
    }

    /// Shell text that reports `name-in` and then waits for `name-go`.
    fn gate(&self, name: &str) -> String {
        format!(
            ": >'{}'\nfor ((n = 0; n < {GATE_SECONDS}0; n++)); do [[ -e '{}' ]] && break; sleep 0.1; done",
            self.at(&format!("{name}-in")).display(),
            self.at(&format!("{name}-go")).display(),
        )
    }

    fn entered(&self, name: &str) {
        let path = self.at(&format!("{name}-in"));
        poll(|| path.exists());
    }

    fn open(&self, name: &str) {
        fs::write(self.at(&format!("{name}-go")), "").unwrap();
    }

    /// `dot` with `args` on this account.
    fn dot(&self, args: &[&str]) -> Command {
        let model = self.fixture.command(&[]);
        let mut command = Command::new(model.get_program());
        command.args(args).env_clear();
        for (key, value) in model.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            }
        }
        command
            .current_dir(&self.fixture.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn start(&self, args: &[&str]) -> Running {
        Running::start(
            self.dot(args),
            self.at(&format!("stderr-{}", args.join("-").replace('/', "_"))),
        )
    }

    /// A `dot test NAME` whose suite runs and waits for `NAME-go`.
    fn hold_with_test(&self, name: &str) -> Running {
        self.suite(name, &self.gate(name));
        let run = self.start(&["test", name]);
        self.entered(name);
        run
    }

    /// An update that holds the lock and waits for `update-go`.
    fn hold_with_update(&self) -> Running {
        self.on_update(&self.gate("update"));
        let run = self.start(&["update", "--quiet"]);
        self.entered("update");
        run
    }

    /// Wait until an update stands at the turnstile, and say which process.
    fn waiting_update(&self) -> u32 {
        let path = self.state("operation.waiting");
        let mut pid = 0;
        poll(|| {
            let text = fs::read_to_string(&path).unwrap_or_default();
            pid = text
                .strip_prefix("pid\t")
                .and_then(|rest| rest.trim().parse().ok())
                .unwrap_or(0);
            pid != 0
        });
        pid
    }

    /// Outcome lines of scheduled updates, without their times.
    fn log(&self) -> Vec<String> {
        fs::read_to_string(self.state("update.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.split_once(' ').unwrap().1.to_string())
            .collect()
    }
}

/// Date `path` back, as if it had been written `seconds` ago.
fn make_older(path: &std::path::Path, seconds: u64) {
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(seconds))
        .unwrap();
}

/// A started `dot`, killed when a case fails before it ended.
struct Running {
    child: Option<Child>,
    stderr: PathBuf,
}

impl Running {
    fn start(mut command: Command, stderr: PathBuf) -> Self {
        command.stderr(fs::File::create(&stderr).unwrap());
        Self {
            child: Some(command.spawn().unwrap()),
            stderr,
        }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().unwrap().id()
    }

    fn said(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap()
    }

    fn says(&self, text: &str) {
        poll(|| self.said().contains(text));
    }

    fn signal(&self, signal: i32) {
        // SAFETY: the child is not reaped yet, so its PID is its own.
        assert_eq!(
            unsafe { libc::kill(i32::try_from(self.pid()).unwrap(), signal) },
            0
        );
    }

    /// Its exit code (`None` after a signal), stdout and stderr.
    fn end(mut self) -> (Option<i32>, String, String) {
        let mut child = self.child.take().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("still running, after it said: {}", self.said());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            self.said(),
        )
    }

    fn succeeds(self) -> String {
        let (code, stdout, stderr) = self.end();
        assert_eq!(code, Some(0), "stdout: {stdout}\nstderr: {stderr}");
        stderr
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn an_update_gets_its_turn_between_three_endless_test_loops() {
    let account = Account::new();
    let journal = account.at("journal");
    let note = |word: &str| format!("echo {word} >>'{}'", journal.display());
    account.suite("loop", &format!("{}\nsleep 0.4", note("test")));
    account.on_update(&note("update"));
    let tests = |text: &str| text.lines().filter(|line| *line == "test").count();
    let read = || fs::read_to_string(&journal).unwrap_or_default();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for turn in 0..3 {
            let (account, stop) = (&account, &stop);
            scope.spawn(move || {
                // Out of step, so that one always runs while another ends.
                std::thread::sleep(Duration::from_millis(130 * turn));
                while !stop.load(Ordering::SeqCst) {
                    let output = account.dot(&["test"]).output().unwrap();
                    // No loop pays for the update with a failed run.
                    success(&output);
                }
            });
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for round in 1..=3 {
                let before = tests(&read());
                poll(|| tests(&read()) >= before + 3);
                let update = account.start(&["update", "--cron"]);
                account.waiting_update();
                let asked = tests(&read());
                let said = update.succeeds();
                assert_eq!(said, "", "a scheduled update prints nothing");
                let text = read();
                let upto = text.rmatch_indices("update\n").next().unwrap().0;
                let between = tests(&text[..upto]) - asked;
                // A test that had passed the turnstile may still have to start
                // its suite: one for each loop, and never a second one.
                assert!(between <= 3, "{between} tests overtook the update");
                assert_eq!(account.log().len(), round);
            }
        }));
        stop.store(true, Ordering::SeqCst);
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    });
    for line in account.log() {
        assert!(line.starts_with("ok update"), "{line}");
    }
}

#[test]
fn a_hand_run_update_says_what_it_waits_for_and_a_scheduled_one_logs_it() {
    let account = Account::new();
    let seen = account.at("seen");
    account.on_update(&format!(
        "echo \"${{DOT_UPDATE_WAITED-nothing}}\" >'{}'",
        seen.display()
    ));
    let first = account.hold_with_test("one");
    let update = account.start(&["update", "--quiet"]);
    update.says(&format!(
        "dot update waits for dot test (pid {}) to finish, at most 10 minutes",
        first.pid()
    ));
    assert!(update.said().contains("Ctrl-C"), "{}", update.said());
    account.open("one");
    first.succeeds();
    let said = update.succeeds();
    assert_eq!(said.lines().count(), 1, "said once: {said}");
    assert!(account.log().is_empty(), "the log is for scheduled runs");

    let second = account.hold_with_test("two");
    let cron = account.start(&["update", "--cron"]);
    account.waiting_update();
    // The log counts whole seconds.
    std::thread::sleep(Duration::from_millis(1200));
    account.open("two");
    second.succeeds();
    assert_eq!(cron.succeeds(), "");
    let log = account.log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].starts_with("ok update (waited "), "{log:?}");
    // The time is for the log alone, not for what an update starts.
    assert_eq!(fs::read_to_string(seen).unwrap(), "nothing\n");
}

#[test]
fn inspections_queue_behind_a_waiting_update_and_then_run() {
    let account = Account::new();
    account.suite(
        "later",
        &format!(": >'{}'", account.at("later-ran").display()),
    );
    account.on_update(&account.gate("update"));
    let holder = account.hold_with_test("one");
    let update = account.start(&["update", "--quiet"]);
    let pid = account.waiting_update();
    assert_eq!(pid, update.pid());
    let queued: Vec<Running> = [&["test", "later"][..], &["doctor"], &["fetch"]]
        .into_iter()
        .map(|args| account.start(args))
        .collect();
    for (run, word) in queued.iter().zip(["test", "doctor", "fetch"]) {
        run.says(&format!(
            "dot {word} waits for a waiting dot update (pid {pid}) that goes first, at most 15 minutes"
        ));
    }
    account.open("one");
    holder.succeeds();
    // The update runs now, and they go on waiting for the same one.
    account.entered("update");
    assert!(!account.at("later-ran").exists());
    account.open("update");
    update.succeeds();
    for run in queued {
        let (code, _, stderr) = run.end();
        assert_ne!(code, Some(75), "{stderr}");
        assert_eq!(stderr.matches(" waits for ").count(), 1, "{stderr}");
    }
    assert!(account.at("later-ran").exists());
}

#[test]
fn an_inspection_waits_for_a_running_update() {
    let account = Account::new();
    account.suite("later", ":");
    let update = account.hold_with_update();
    // Shells list the suites while the user presses Tab.
    for option in ["--list", "-l"] {
        let (code, stdout, stderr) = account.start(&["test", option]).end();
        assert_eq!((code, stdout.as_str()), (Some(75), ""), "{stderr}");
        assert!(!stderr.contains("waits"), "{stderr}");
    }
    let test = account.start(&["test", "later"]);
    test.says(&format!(
        "dot test waits for a running dot update, init, or push (pid {}) to finish",
        update.pid()
    ));
    account.open("update");
    update.succeeds();
    test.succeeds();
}

#[test]
fn doctor_reports_an_update_that_hangs_instead_of_waiting_for_it() {
    let account = Account::new();
    let update = account.hold_with_update();
    for file in ["operation.lock", "update.lock.d/owner"] {
        make_older(&account.state(file), 3 * 3600);
    }
    // Its real limit of fifteen minutes is beyond this file's deadline.
    let (_, stdout, stderr) = account.start(&["doctor"]).end();
    assert_eq!(stderr, "");
    for row in [
        "update has been running for 3h0m".to_string(),
        format!("if it is hung, stop it ('kill {}')", update.pid()),
        "Overlays".to_string(),
    ] {
        assert!(stdout.contains(&row), "{row}: {stdout}");
    }
    // Only doctor goes past it. Any other command still needs the lock.
    account.suite("later", ":");
    for args in [&["update"][..], &["test", "later"], &["fetch"], &["push"]] {
        let mut command = account.dot(args);
        command.env("_DOT_OPERATION_WAIT_SECONDS", "1");
        let (code, _, stderr) = Running::start(command, account.at("refused")).end();
        assert_eq!(code, Some(75), "{args:?}: {stderr}");
    }
    account.open("update");
    update.succeeds();
}

#[test]
fn doctor_reports_a_push_that_hangs() {
    let account = Account::new();
    // `push` and `init` hold this lock alone. The test process stands in for one.
    let held = dot::update_lock::acquire_operation(
        &account.fixture.home,
        &account.fixture.home.join(".local/state"),
        dot::update_lock::OperationMode::Exclusive,
        true,
        &dot::log::Log::new(false, false),
        None,
        &mut Vec::new(),
    )
    .unwrap();
    make_older(&account.state("operation.lock"), 3 * 3600);
    let (_, stdout, stderr) = account.start(&["doctor"]).end();
    assert_eq!(stderr, "");
    for row in [
        "'dot push' or 'dot init' has been running for 3h0m".to_string(),
        format!("('kill {}')", std::process::id()),
    ] {
        assert!(stdout.contains(&row), "{row}: {stdout}");
    }
    drop(held);
    let (_, stdout, _) = account.start(&["doctor"]).end();
    assert!(stdout.contains("update lock is clear"), "{stdout}");
}

#[test]
fn doctor_names_what_keeps_scheduled_updates_from_running() {
    let account = Account::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    account.dot(&["update", "--cron"]).output().unwrap();
    fs::write(
        account.state("update.last-success"),
        format!("{}\n", now - 3 * 3600),
    )
    .unwrap();
    for stamp in ["update.last-converged", "update.last-run"] {
        fs::remove_file(account.state(stamp)).unwrap();
    }
    // The line stands at the end of a long log.
    let log = account.state("update.log");
    let long = format!("{} ok update\n", now - 4 * 3600).repeat(200);
    fs::write(&log, long).unwrap();
    let holder = account.hold_with_test("one");
    let mut cron = account.dot(&["update", "--cron"]);
    cron.env("_DOT_OPERATION_WAIT_SECONDS", "1");
    assert_eq!(cron.output().unwrap().status.code(), Some(75));
    let pid = holder.pid();
    let (_, stdout, _) = account.start(&["doctor"]).end();
    for row in [
        "cron update has not succeeded recently".to_string(),
        "ago: a test, doctor, or fetch is running".to_string(),
        format!("- dot test (pid {pid})"),
        format!("let it finish, or end it ('kill {pid}; kill -CONT {pid}')"),
    ] {
        assert!(stdout.contains(&row), "{row}: {stdout}");
    }
    assert!(!stdout.contains("crontab -l"), "{stdout}");
    // When cron has stopped since, its schedule is the question again.
    let text = fs::read_to_string(&log).unwrap();
    let (before, last) = text.trim_end().rsplit_once('\n').unwrap();
    let (_, what) = last.split_once(' ').unwrap();
    fs::write(&log, format!("{before}\n{} {what}\n", now - 3 * 3600)).unwrap();
    let (_, stdout, _) = account.start(&["doctor"]).end();
    assert!(stdout.contains("crontab -l"), "{stdout}");
    account.open("one");
    holder.succeeds();
}

#[test]
fn every_wait_ends_at_its_limit_with_75() {
    let account = Account::new();
    let limited = |args: &[&str], name: &str| {
        let mut command = account.dot(args);
        command.env("_DOT_OPERATION_WAIT_SECONDS", "3");
        Running::start(command, account.at(name)).end()
    };
    let holder = account.hold_with_test("one");
    let (code, stdout, stderr) = limited(&["update"], "hand");
    assert_eq!((code, stdout.as_str()), (Some(75), ""), "{stderr}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 2, "{stderr}");
    assert!(lines[0].contains("at most 3 seconds"), "{stderr}");
    assert_eq!(
        lines[1],
        "  warning: another dot operation is already running"
    );
    let (code, stdout, stderr) = limited(&["update", "--cron"], "cron");
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(75), "", ""));
    let log = account.log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(
        log[0].starts_with("skip busy a test, doctor, or fetch is running (waited "),
        "{log:?}"
    );
    account.open("one");
    holder.succeeds();

    let update = account.hold_with_update();
    let (code, stdout, stderr) = limited(&["test"], "test");
    assert_eq!((code, stdout.as_str()), (Some(75), ""), "{stderr}");
    assert!(
        stderr.ends_with(&format!(
            "  warning: another dot operation is already running (pid {})\n",
            update.pid()
        )),
        "{stderr}"
    );
    account.open("update");
    update.succeeds();
}

#[test]
fn one_waiting_update_is_enough() {
    let account = Account::new();
    let holder = account.hold_with_test("one");
    let first = account.start(&["update", "--quiet"]);
    let pid = account.waiting_update();
    let (code, stdout, stderr) = account.start(&["update", "--verbose"]).end();
    assert_eq!((code, stdout.as_str()), (Some(75), ""));
    assert_eq!(
        stderr,
        format!("  warning: another dot update is already waiting (pid {pid})\n")
    );
    let (code, _, stderr) = account.start(&["update", "--cron"]).end();
    assert_eq!((code, stderr.as_str()), (Some(75), ""));
    assert_eq!(
        account.log(),
        ["skip busy another update is already waiting"]
    );
    account.open("one");
    holder.succeeds();
    first.succeeds();
}

/// Between the end of the last test and the next look of the waiting update,
/// the operation lock is free. The turn still belongs to the waiting one.
#[test]
fn a_new_update_does_not_overtake_a_waiting_one() {
    let account = Account::new();
    fs::create_dir_all(account.state("")).unwrap();
    // Stands in for an update that waits and has not looked again yet.
    let waiting = lock_file(&account.state("operation.waiting"));
    assert!(try_exclusive(&waiting));
    let (code, _, stderr) = account.start(&["update"]).end();
    assert_eq!(code, Some(75), "{stderr}");
    assert_eq!(stderr, "  warning: another dot update is already waiting\n");
    drop(waiting);
    account.start(&["update", "--quiet"]).succeeds();
}

/// An older release signs the lock without its start.
#[test]
fn a_child_of_an_older_release_is_refused_at_once() {
    let account = Account::new();
    fs::create_dir_all(account.state("")).unwrap();
    let operation = lock_file(&account.state("operation.lock"));
    assert!(try_exclusive(&operation));
    fs::write(
        account.state("operation.lock"),
        format!("pid\t{}\n", std::process::id()),
    )
    .unwrap();
    let (code, _, stderr) = account.start(&["fetch"]).end();
    assert_eq!(code, Some(75), "{stderr}");
    assert!(!stderr.contains("waits"), "{stderr}");
}

#[test]
fn init_and_push_are_refused_at_once() {
    let account = Account::new();
    let holder = account.hold_with_test("one");
    for args in [&["push"][..], &["init", "/nonexistent/dotfiles"]] {
        let (code, _, stderr) = account.start(args).end();
        assert_eq!(code, Some(75), "{args:?}: {stderr}");
        assert!(!stderr.contains("waits"), "{args:?}: {stderr}");
    }
    account.open("one");
    holder.succeeds();
}

#[test]
fn a_killed_waiter_holds_nobody_up() {
    let account = Account::new();
    account.suite("later", ":");
    let holder = account.hold_with_test("one");
    let update = account.start(&["update", "--quiet"]);
    account.waiting_update();
    update.signal(libc::SIGKILL);
    assert_eq!(update.end().0, None);
    // Its name is still in the file; only the lock counts, and that is gone.
    let said = account.start(&["test", "later"]).succeeds();
    assert_eq!(said, "");
    account.open("one");
    holder.succeeds();
}

#[test]
fn a_signal_ends_every_wait_cleanly() {
    let account = Account::new();
    account.suite("later", ":");
    let holder = account.hold_with_test("one");
    for (signal, status) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        let update = account.start(&["update"]);
        update.says(" waits for ");
        update.signal(signal);
        let (code, stdout, stderr) = update.end();
        assert_eq!((code, stdout.as_str()), (Some(status), ""), "{stderr}");
        assert_eq!(stderr.lines().count(), 1, "only the notice: {stderr}");
        assert_eq!(
            fs::read_to_string(account.state("operation.waiting")).unwrap(),
            ""
        );
        assert_eq!(account.start(&["test", "later"]).succeeds(), "");
    }
    let cron = account.start(&["update", "--cron"]);
    account.waiting_update();
    cron.signal(libc::SIGTERM);
    assert_eq!(cron.end().0, Some(143));
    assert!(account.log().is_empty(), "a signal is no outcome");
    account.open("one");
    holder.succeeds();

    let update = account.hold_with_update();
    let test = account.start(&["test", "later"]);
    test.says(" waits for ");
    test.signal(libc::SIGINT);
    assert_eq!(test.end().0, Some(130));
    account.open("update");
    update.succeeds();
}

/// Commands that a suite starts would wait for their own test run, whether or
/// not the suite kept the variable that says so.
#[test]
fn what_a_suite_starts_never_waits_for_its_own_run() {
    let account = Account::new();
    let dot = account.dot(&[]);
    let program = dot.get_program().to_str().unwrap();
    let results = account.at("results");
    let call = |clean: &str, args: &str| {
        format!(
            "{clean} '{program}' {args} >/dev/null 2>&1\necho \"{args} $?\" >>'{}'",
            results.display()
        )
    };
    // The last one starts while an update waits for this very test run.
    account.suite(
        "nested",
        &[
            call("", "update --quiet"),
            call("env -u DOT_TEST", "update --quiet"),
            account.gate("nested"),
            call("", "fetch"),
            call("env -u DOT_TEST", "fetch"),
        ]
        .join("\n"),
    );
    let holder = account.start(&["test", "nested"]);
    account.entered("nested");
    let update = account.start(&["update", "--quiet"]);
    account.waiting_update();
    account.open("nested");
    holder.succeeds();
    update.succeeds();
    let results = fs::read_to_string(&results).unwrap();
    let codes: Vec<&str> = results
        .lines()
        .map(|line| line.rsplit_once(' ').unwrap().1)
        .collect();
    assert_eq!(&codes[..2], ["75", "75"], "{results}");
    assert_eq!(codes.len(), 4, "{results}");
    assert!(!codes[2..].contains(&"75"), "{results}");
}

/// A suite may update an account of its own while an update waits here.
#[test]
fn another_account_is_another_queue() {
    let account = Account::new();
    let scratch = account.at("scratch");
    fs::create_dir_all(scratch.join(".config/dot")).unwrap();
    fs::write(
        scratch.join(".config/dot/config"),
        "version=1\ndependency_provider=none\n",
    )
    .unwrap();
    let dot = account.dot(&[]);
    account.suite(
        "scratch",
        &format!(
            "{}\nenv -u DOT_TEST -u XDG_CONFIG_HOME -u XDG_STATE_HOME HOME='{}' '{}' update --quiet || exit 9",
            account.gate("scratch"),
            scratch.display(),
            dot.get_program().to_str().unwrap(),
        ),
    );
    let holder = account.start(&["test", "scratch"]);
    account.entered("scratch");
    let update = account.start(&["update", "--quiet"]);
    account.waiting_update();
    account.open("scratch");
    holder.succeeds();
    update.succeeds();
}

#[test]
fn what_an_update_starts_never_waits_for_it() {
    let account = Account::new();
    let dot = account.dot(&[]);
    let code = account.at("code");
    account.on_update(&format!(
        "env -u DOT_UPDATE_LOCK_TOKEN -u DOT_TEST '{}' fetch >/dev/null 2>&1 || echo $? >'{}'",
        dot.get_program().to_str().unwrap(),
        code.display()
    ));
    account.start(&["update", "--quiet"]).succeeds();
    assert_eq!(fs::read_to_string(code).unwrap(), "75\n");
}

/// While an update replaces its own program, only the lock of older releases
/// says that it still runs.
#[test]
fn an_inspection_waits_for_the_lock_of_older_releases() {
    let account = Account::new();
    account.suite("later", ":");
    let mut owner = Command::new("sleep")
        .arg(GATE_SECONDS.to_string())
        .spawn()
        .unwrap();
    let lock = account.state("update.lock.d");
    fs::create_dir_all(&lock).unwrap();
    let record = dot::update_lock::Owner {
        pid: owner.id(),
        start: dot::update_lock::process_start(owner.id(), None).unwrap(),
        token: "token".into(),
    };
    fs::write(
        dot::update_lock::owner_file(&lock),
        dot::update_lock::format_owner(&record),
    )
    .unwrap();
    let test = account.start(&["test", "later"]);
    test.says(&format!("(pid {}) to finish", owner.id()));
    // An update is refused there as ever.
    assert_eq!(account.start(&["update"]).end().0, Some(75));
    fs::remove_dir_all(&lock).unwrap();
    owner.kill().unwrap();
    owner.wait().unwrap();
    test.succeeds();
}

/// A turnstile that cannot be used costs the queue, not the commands.
#[test]
fn a_broken_turnstile_leaves_the_operation_lock_in_charge() {
    let account = Account::new();
    fs::create_dir_all(account.state("")).unwrap();
    std::os::unix::fs::symlink(account.at("elsewhere"), account.state("operation.waiting"))
        .unwrap();
    let holder = account.hold_with_test("one");
    account.suite("later", ":");
    account.start(&["test", "later"]).succeeds();
    let (code, _, stderr) = account.start(&["update"]).end();
    assert_eq!(code, Some(75), "{stderr}");
    assert!(!stderr.contains("waits"), "{stderr}");
    account.open("one");
    holder.succeeds();
    account.start(&["update", "--quiet"]).succeeds();
    assert!(!account.at("elsewhere").exists(), "never through a link");
}

/// Hooks of a mutation need not know that they run under one: `dot push` tells
/// nobody. The refusal must not depend on who else waits either. An update
/// stands in for the push here, without the lock that only updates take.
#[test]
fn a_child_of_the_holder_is_refused_beside_a_waiting_update_too() {
    let account = Account::new();
    let dot = account.dot(&[]);
    let code = account.at("code");
    account.on_update(&format!(
        "{}\nmv '{lock}' '{lock}.aside'\nenv -u DOT_UPDATE_LOCK_TOKEN -u DOT_TEST '{}' fetch >/dev/null 2>&1 || echo $? >'{}'\nmv '{lock}.aside' '{lock}'",
        account.gate("update"),
        dot.get_program().to_str().unwrap(),
        code.display(),
        lock = account.state("update.lock.d").display(),
    ));
    let update = account.start(&["update", "--quiet"]);
    account.entered("update");
    // An update that waits for its turn, but not for its answer.
    let waiting = lock_file(&account.state("operation.waiting"));
    assert!(try_exclusive(&waiting));
    account.open("update");
    update.succeeds();
    assert_eq!(fs::read_to_string(code).unwrap(), "75\n");
}

/// The record of a killed test names a process that is somebody else by now,
/// here an ancestor of every command of this case.
#[test]
fn a_leftover_record_makes_nobody_an_ancestor() {
    let account = Account::new();
    let holder = account.hold_with_test("one");
    let leftover = format!("inspection\t{}\t1\ttest\n", std::process::id());
    std::io::Write::write_all(
        &mut fs::File::options()
            .append(true)
            .open(account.state("operation.lock"))
            .unwrap(),
        leftover.as_bytes(),
    )
    .unwrap();
    let update = account.start(&["update", "--quiet"]);
    update.says(&format!(
        "waits for dot test (pid {}) to finish",
        holder.pid()
    ));
    // It does not let a later test pass by the update either.
    account.suite("later", ":");
    let later = account.start(&["test", "later"]);
    later.says(" waits for a waiting dot update");
    account.open("one");
    holder.succeeds();
    update.succeeds();
    later.succeeds();
}

/// While an update replaces its own program, it must get the operation lock
/// back whenever it asks, however many inspections wait and however slowly
/// this system answers whether the update still runs.
#[test]
fn waiting_inspections_leave_the_lock_to_an_update_that_replaces_itself() {
    let account = Account::new();
    account.suite("later", ":");
    let mut owner = Command::new("sleep")
        .arg(GATE_SECONDS.to_string())
        .spawn()
        .unwrap();
    let asked = account.at("asked");
    let tools = account.at("tools");
    fixture::executable(
        &tools.join("ps"),
        &format!("echo >>'{}'\nsleep 0.5\necho started", asked.display()),
    );
    let lock = account.state("update.lock.d");
    fs::create_dir_all(&lock).unwrap();
    fs::write(
        dot::update_lock::owner_file(&lock),
        format!("pid\t{}\nstart\tstarted\ntoken\ttoken\n", owner.id()),
    )
    .unwrap();
    let path = std::env::join_paths(
        std::iter::once(tools)
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let waiting: Vec<Running> = (0..4)
        .map(|number| {
            let mut command = account.dot(&["test", "later"]);
            command.env("PATH", &path);
            Running::start(command, account.at(&format!("waiting-{number}")))
        })
        .collect();
    for run in &waiting {
        run.says(" waits for ");
    }
    let questions = || fs::read_to_string(&asked).unwrap().len();
    let before = questions();
    let operation = lock_file(&account.state("operation.lock"));
    // Until every one of them has asked twice more, on average.
    poll(|| {
        assert!(try_exclusive(&operation), "a waiting test holds the lock");
        // SAFETY: the descriptor is open for the whole call.
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&operation), libc::LOCK_UN) };
        questions() >= before + 2 * waiting.len()
    });
    fs::remove_dir_all(&lock).unwrap();
    owner.kill().unwrap();
    owner.wait().unwrap();
    for run in waiting {
        run.succeeds();
    }
}

/// The program can be another one after a wait. The command then runs in the
/// new one, not in old code beside new library files.
#[test]
fn a_waiting_command_continues_in_the_program_that_is_installed_now() {
    let account = Account::new();
    let program = account.fixture.root.join("dot");
    let replace = |text: &str| {
        let next = account.at("next");
        fixture::executable(
            &next,
            &format!("echo \"{text}: $*, home $HOME, waited $((DOT_UPDATE_WAITED > 0))\""),
        );
        fs::rename(&next, &program).unwrap();
    };
    let home = account.fixture.home.display();
    replace("old");
    account.suite("later", ":");
    let update = account.hold_with_update();
    let test = account.start(&["test", "later"]);
    test.says(" waits for ");
    // The log counts whole seconds.
    std::thread::sleep(Duration::from_secs(1));
    replace("new");
    account.open("update");
    update.succeeds();
    let (code, stdout, stderr) = test.end();
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, format!("new: test later, home {home}, waited 1\n"));
    // Nothing of the first process holds the lock.
    assert!(try_exclusive(&lock_file(&account.state("operation.lock"))));

    let holder = account.hold_with_test("one");
    let update = account.start(&["update", "--force"]);
    update.says(" waits for ");
    std::thread::sleep(Duration::from_secs(1));
    replace("newer");
    account.open("one");
    holder.succeeds();
    let (code, stdout, stderr) = update.end();
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        format!("newer: update --force, home {home}, waited 1\n")
    );
}

fn lock_file(path: &std::path::Path) -> fs::File {
    fs::File::options()
        .read(true)
        .append(true)
        .create(true)
        .open(path)
        .unwrap()
}

fn try_exclusive(file: &fs::File) -> bool {
    // SAFETY: the descriptor is open for the whole call.
    unsafe {
        libc::flock(
            std::os::fd::AsRawFd::as_raw_fd(file),
            libc::LOCK_EX | libc::LOCK_NB,
        ) == 0
    }
}
