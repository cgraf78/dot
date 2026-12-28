//! Whose turn it is when an update and inspections want the same account.
//!
//! The operation lock ([`crate::update_lock`]) lets inspections (`test`,
//! `doctor`, `fetch`) overlap. While several of them follow each other, there
//! is never a moment without one, and an update that only tries the lock would
//! never run. So an update that meets inspections waits for its turn, and
//! inspections that start later queue behind it.
//!
//! The queue is a second `flock`, on `operation.waiting` beside the operation
//! lock, used as a turnstile:
//!
//! - An inspection passes it: it holds the turnstile shared, only while it
//!   takes the operation lock.
//! - A waiting update blocks it: it holds the turnstile exclusively until it
//!   has the operation lock. The inspections already running end, and no new
//!   one gets past.
//!
//! Both are kernel locks, so a waiter that dies leaves nothing to clean up.
//! Every wait has a limit, after which the command is refused as if it had
//! never waited. A release that does not know the turnstile ignores it and
//! still obeys the operation lock.
//!
//! Some commands must not wait, because what they would wait for waits for
//! them: a `dot` that a test suite, a hook, or any other child of a running
//! operation starts. The command boundary gives those that it recognizes no
//! limit to wait for (`limit`); the others are recognized here, by looking
//! for the holder among their own ancestors.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::errors::{Error, Result};
use crate::log::Log;
use crate::update_lock::{
    self, Holder, LockHolder, OPERATION_GRACE, OperationClaim, OperationGuard, OperationMode,
};

/// Turnstile file name, beside the operation lock.
pub const WAITING_LOCK_NAME: &str = "operation.waiting";

/// Longest wait of an update for the inspections before it. A scheduled run
/// comes back within the hour anyway, and nobody at a prompt waits longer.
pub const UPDATE_LIMIT: Duration = Duration::from_secs(10 * 60);

/// Longest wait of an inspection for the update before it: longer than an
/// update waits, so that one queued behind a waiting update is not refused
/// before that update even started.
pub const INSPECTION_LIMIT: Duration = Duration::from_secs(15 * 60);

/// Test-only replacement for both limits, in seconds.
const LIMIT_ENV: &str = "_DOT_OPERATION_WAIT_SECONDS";

/// Pause between two tries within the grace of a first try.
const QUICK_RETRY: Duration = Duration::from_millis(5);
/// Pause between two tries of a waiting update.
const UPDATE_RETRY: Duration = Duration::from_millis(100);
/// Pause between two tries of a waiting inspection. On macOS each one starts a
/// `ps` while an update runs (see [`OperationClaim::older_update`]).
const INSPECTION_RETRY: Duration = Duration::from_millis(500);
/// Longest sleep without a look at a received signal.
const SIGNAL_CHECK: Duration = Duration::from_millis(50);

/// Holders that a notice names; the rest are counted.
const MAX_NAMED_HOLDERS: usize = 3;

/// How long a command waits for its turn, or `None` when it must not wait.
///
/// `init` and `push` are typed by somebody who can type them again. A command
/// with a lock claim of its own belongs to a running update, and one with
/// `DOT_TEST=1` to a running test suite.
pub(crate) fn limit(command: &str, runtime: &crate::app::Runtime) -> Option<Duration> {
    let normal = match command {
        "update" => UPDATE_LIMIT,
        "test" | "doctor" | "fetch" => INSPECTION_LIMIT,
        _ => return None,
    };
    if runtime.value("DOT_TEST") == Some(OsStr::new("1"))
        || runtime
            .value("DOT_UPDATE_LOCK_TOKEN")
            .is_some_and(|token| !token.is_empty())
    {
        return None;
    }
    let replaced = runtime
        .value(LIMIT_ENV)
        .and_then(OsStr::to_str)
        .and_then(|seconds| seconds.parse().ok())
        .map(Duration::from_secs);
    Some(replaced.unwrap_or(normal))
}

/// One command asking for the operation lock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Request<'a> {
    /// Account whose lock it is.
    pub(crate) home: &'a Path,
    /// Resolved XDG state home, for a previous release's lock.
    pub(crate) legacy_state: &'a Path,
    /// Command word, as the user typed it after `dot`.
    pub(crate) command: &'a str,
    /// How the command holds the lock.
    pub(crate) mode: OperationMode,
    /// Handoff claim this process may already hold.
    pub(crate) prior_token: Option<&'a str>,
    /// How long it may wait (see [`limit`]).
    pub(crate) limit: Option<Duration>,
    /// Whether to print neither the notice nor the refusal.
    pub(crate) quiet: bool,
}

/// What became of a [`Request`].
#[derive(Debug)]
pub(crate) struct Answer {
    /// The lock, or why the command does not get it. A refusal has been
    /// printed unless the request is quiet or a signal ended the wait.
    pub(crate) result: Result<OperationGuard>,
    /// Time spent queueing; zero for a command that got its answer at once.
    pub(crate) waited: Duration,
}

/// Take the operation lock for `request`, waiting for its turn if it may.
pub(crate) fn acquire(request: &Request<'_>, log: &Log, stderr: &mut dyn Write) -> Answer {
    let mut queue = Queue {
        request,
        log,
        stderr,
        started: Instant::now(),
        told: false,
    };
    let result = match (request.limit, request.mode) {
        (None, _) => request.claim().take(OPERATION_GRACE),
        (Some(limit), OperationMode::Exclusive) => queue.follow_inspections(limit),
        (Some(limit), OperationMode::Shared) => queue.follow_mutation(limit),
    };
    let waited = if queue.told {
        queue.started.elapsed()
    } else {
        Duration::ZERO
    };
    if let Err(Error::LockBusy { message, .. }) = &result {
        // Whoever pressed Ctrl-C knows why the command ended.
        if !request.quiet && !interrupted() {
            log.warn(stderr, message);
        }
    }
    Answer { result, waited }
}

fn interrupted() -> bool {
    crate::cancellation::check().is_err()
}

impl Request<'_> {
    fn claim(&self) -> OperationClaim<'_> {
        OperationClaim {
            home: self.home,
            legacy_state: self.legacy_state,
            mode: self.mode,
            command: self.command,
            prior_token: self.prior_token,
        }
    }
}

/// A request while it waits.
struct Queue<'a> {
    request: &'a Request<'a>,
    log: &'a Log,
    stderr: &'a mut dyn Write,
    started: Instant,
    /// Whether the command queues: set with the notice, which is said once.
    told: bool,
}

impl Queue<'_> {
    /// An update: wait for the inspections that run now, ahead of later ones.
    fn follow_inspections(&mut self, limit: Duration) -> Result<OperationGuard> {
        let turnstile = Turnstile::open(self.request.home).ok();
        let mut first = {
            // An update that waits already has the first turn. Its next look
            // may be a moment away when the last inspection ends.
            let _pass = match &turnstile {
                Some(turnstile) => turnstile.pass()?,
                None => None,
            };
            self.request.claim().take(Duration::ZERO)
        };
        if !held_by_inspection(&first) && matches!(first, Err(Error::LockBusy { .. })) {
            // An update never waits for another update, `init`, or `push`: it
            // would only repeat what the other one is doing. One that is just
            // ending may leave the lock to an inspection.
            first = self.request.claim().take(OPERATION_GRACE);
        }
        if !held_by_inspection(&first) {
            return first;
        }
        if inside(&ancestors(), &update_lock::inspections(self.request.home)) {
            return first;
        }
        // Without a turnstile there is no turn to wait for.
        let Some(turnstile) = turnstile else {
            return self.request.claim().take(OPERATION_GRACE);
        };
        let _blocked = match turnstile.block(|| self.ended(limit)) {
            Ok(held) => held,
            Err(waiting @ Error::LockBusy { .. }) => return Err(waiting),
            Err(_) => return first,
        };
        loop {
            let settled = self.started.elapsed() >= OPERATION_GRACE;
            match self.request.claim().take(Duration::ZERO) {
                Err(Error::LockBusy {
                    message,
                    holder,
                    pid,
                }) => {
                    // The update that waited before this one got its turn. A
                    // shorter moment can be an inspection that trims the file.
                    let overtaken = !self.told && holder == LockHolder::Mutation && settled;
                    if overtaken || self.ended(limit) {
                        return Err(Error::LockBusy {
                            message,
                            holder,
                            pid,
                        });
                    }
                }
                answer => return answer,
            }
            // The last inspection may just be ending.
            if !settled {
                self.pause(limit, QUICK_RETRY);
                continue;
            }
            let holders = update_lock::inspections(self.request.home);
            self.tell(&format!(
                "waits for {} to finish, at most {}; later ones wait behind it",
                name_inspections(&holders),
                minutes(limit),
            ));
            self.pause(limit, UPDATE_RETRY);
        }
    }

    /// An inspection: let an update that runs or waits go first.
    fn follow_mutation(&mut self, limit: Duration) -> Result<OperationGuard> {
        let home = self.request.home;
        let claim = self.request.claim();
        let ancestors = ancestors();
        // A child of an inspection that runs already is part of it.
        if inside(&ancestors, &update_lock::inspections(home)) {
            return claim.take(OPERATION_GRACE);
        }
        let turnstile = Turnstile::open(home).ok();
        loop {
            // The last try is a plain one, for the plain refusal.
            let last = self.ended(limit);
            // Whoever holds the lock can change while this command waits, so
            // each try asks whether it is an ancestor now: then the wait would
            // be for the end of this command itself.
            if update_lock::mutation(home).is_some_and(|pid| ancestors.contains(&pid)) {
                return claim.take(OPERATION_GRACE);
            }
            // While an update replaces its own program, only the lock of older
            // releases stands. A try would take the operation lock for as long
            // as it needs to notice that, and many waiting commands together
            // could keep the update from ever getting it back. So look first.
            let older = if last { None } else { claim.older_update() };
            let before = if let Some(pid) = older {
                if pid.is_some_and(|pid| ancestors.contains(&pid)) {
                    return claim.take(OPERATION_GRACE);
                }
                running(pid)
            } else {
                let passed = match &turnstile {
                    Some(turnstile) => turnstile.pass(),
                    None => Ok(None),
                };
                let answer = match passed {
                    // Dropping the pass right after the try is what lets an
                    // update block the turnstile while inspections wait.
                    Ok(_pass) => claim.take(Duration::ZERO),
                    Err(waiting) => Err(waiting),
                };
                match &answer {
                    Err(Error::LockBusy { .. }) if last => return answer,
                    // An older release signs in a way that only the refusal
                    // beside its lock can trust.
                    Err(Error::LockBusy {
                        holder: LockHolder::Mutation,
                        pid: Some(pid),
                        ..
                    }) if ancestors.contains(pid) => return claim.take(OPERATION_GRACE),
                    Err(Error::LockBusy { holder, pid, .. }) => match holder {
                        LockHolder::WaitingUpdate => {
                            format!("a waiting dot update{} that goes first", process(*pid))
                        }
                        _ => running(*pid),
                    },
                    _ => return answer,
                }
            };
            if self.started.elapsed() < OPERATION_GRACE {
                let pause = if older.is_some() {
                    SIGNAL_CHECK
                } else {
                    QUICK_RETRY
                };
                self.pause(limit, pause);
                continue;
            }
            self.tell(&format!("waits for {before}, at most {}", minutes(limit)));
            self.pause(limit, INSPECTION_RETRY);
        }
    }

    /// Whether waiting is over: the time is up or a signal arrived.
    fn ended(&self, limit: Duration) -> bool {
        interrupted() || self.started.elapsed() >= limit
    }

    /// Say once what the command waits for. On stderr: stdout belongs to what
    /// the command prints when it runs.
    fn tell(&mut self, what: &str) {
        if self.told {
            return;
        }
        self.told = true;
        if !self.request.quiet {
            self.log.warn(
                self.stderr,
                &format!("  dot {} {what} (Ctrl-C ends it)", self.request.command),
            );
        }
    }

    /// Sleep for `pause`, but not past the limit or a received signal.
    fn pause(&self, limit: Duration, pause: Duration) {
        let end = self.started + limit.min(self.started.elapsed() + pause);
        while !interrupted() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::sleep(left.min(SIGNAL_CHECK));
        }
    }
}

/// The turnstile of one account (see the module documentation).
#[derive(Debug)]
struct Turnstile {
    path: PathBuf,
}

/// The turnstile, held. Dropping it closes the descriptor, which releases it.
#[derive(Debug)]
struct Held {
    file: std::fs::File,
    /// Whether this process wrote its ID into the file.
    signed: bool,
}

impl Drop for Held {
    /// Take the name out before the lock goes, so that nobody reads it as the
    /// name of the next one.
    fn drop(&mut self) {
        if self.signed {
            let _ = self.file.set_len(0);
        }
    }
}

impl Turnstile {
    /// The turnstile of `home`. Fails where its file cannot be used.
    fn open(home: &Path) -> Result<Self> {
        let canonical = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        let path = update_lock::operation_lock_path(&canonical).with_file_name(WAITING_LOCK_NAME);
        if let Some(state) = path.parent().and_then(Path::parent) {
            update_lock::secure_parent(state)?;
        }
        update_lock::open_lock_file(&path)?;
        Ok(Self { path })
    }

    /// Go through, unless an update waits: then its refusal. `Ok(None)` means
    /// that the turnstile broke meanwhile, which stops no inspection.
    fn pass(&self) -> Result<Option<Held>> {
        let Ok(file) = update_lock::open_lock_file(&self.path) else {
            return Ok(None);
        };
        match try_lock(&file, libc::LOCK_SH) {
            Some(true) => Ok(Some(Held {
                file,
                signed: false,
            })),
            Some(false) => Err(waiting_update(&file)),
            None => Ok(None),
        }
    }

    /// Keep later inspections out. Those passing right now hold the turnstile
    /// for an instant only; another update that waits keeps it, and one waiting
    /// update is enough. `ended` gives up, as for every other wait.
    fn block(&self, ended: impl Fn() -> bool) -> Result<Held> {
        let started = Instant::now();
        let file = update_lock::open_lock_file(&self.path)?;
        loop {
            match try_lock(&file, libc::LOCK_EX) {
                Some(true) => {
                    let _ = file.set_len(0);
                    let mut writer = &file;
                    let _ = writeln!(writer, "pid\t{}", std::process::id());
                    return Ok(Held { file, signed: true });
                }
                Some(false) => {}
                None => return Err(waiting_update(&file)),
            }
            let other_update = try_lock(&file, libc::LOCK_SH) != Some(true);
            if !other_update {
                // SAFETY: `file` owns the descriptor for the call.
                unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_UN) };
            }
            if ended() || (other_update && started.elapsed() >= OPERATION_GRACE) {
                return Err(waiting_update(&file));
            }
            std::thread::sleep(QUICK_RETRY);
        }
    }
}

/// Try `operation` on `file`: whether it was granted, or `None` when the
/// filesystem cannot lock.
fn try_lock(file: &std::fs::File, operation: libc::c_int) -> Option<bool> {
    // SAFETY: `file` owns a valid descriptor for the call, and flock only
    // changes the advisory lock associated with it.
    if unsafe {
        libc::flock(
            std::os::fd::AsRawFd::as_raw_fd(file),
            operation | libc::LOCK_NB,
        )
    } == 0
    {
        return Some(true);
    }
    let error = std::io::Error::last_os_error().raw_os_error();
    matches!(error, Some(libc::EWOULDBLOCK | libc::EINTR)).then_some(false)
}

/// The refusal of a command that another waiting update keeps out.
fn waiting_update(file: &std::fs::File) -> Error {
    let pid = update_lock::operation_holder(file);
    Error::LockBusy {
        message: format!(
            "  warning: another dot update is already waiting{}",
            process(pid)
        ),
        holder: LockHolder::WaitingUpdate,
        pid,
    }
}

/// Whether `answer` is the refusal beside a running inspection.
fn held_by_inspection(answer: &Result<OperationGuard>) -> bool {
    matches!(
        answer,
        Err(Error::LockBusy {
            holder: LockHolder::Inspection,
            ..
        })
    )
}

/// This process and those that it descends from.
fn ancestors() -> Vec<u32> {
    /// More levels than any real process tree has; a guard against a loop in
    /// parents read one after the other.
    const MAX_LEVELS: usize = 256;

    std::iter::successors(Some(std::process::id()), |pid| {
        crate::cleanup::parent_and_start(*pid)
            .map(|(parent, _)| parent)
            .filter(|parent| *parent > 1)
    })
    .take(MAX_LEVELS)
    .collect()
}

/// Whether one of `holders` is among `ancestors`.
fn inside(ancestors: &[u32], holders: &[Holder]) -> bool {
    holders.iter().any(|holder| ancestors.contains(&holder.pid))
}

/// A process ID for a reader, when it is known.
fn process(pid: Option<u32>) -> String {
    pid.map_or_else(String::new, |pid| format!(" (pid {pid})"))
}

/// A mutation that holds the lock, for a reader.
fn running(pid: Option<u32>) -> String {
    format!(
        "a running dot update, init, or push{} to finish",
        process(pid)
    )
}

/// The inspections of `holders` for a reader: `dot test (pid 12), ...`.
fn name_inspections(holders: &[Holder]) -> String {
    let mut names: Vec<String> = holders
        .iter()
        .filter(|holder| !holder.command.is_empty())
        .map(|holder| format!("dot {} (pid {})", holder.command, holder.pid))
        .collect();
    if names.is_empty() {
        return "a running dot test, doctor, or fetch".to_string();
    }
    let more = names.len().saturating_sub(MAX_NAMED_HOLDERS);
    names.truncate(MAX_NAMED_HOLDERS);
    let mut text = names.join(", ");
    if more > 0 {
        text.push_str(&format!(" and {more} more"));
    }
    text
}

/// `limit` for a reader.
fn minutes(limit: Duration) -> String {
    match limit.as_secs() {
        seconds if seconds < 60 => format!("{seconds} seconds"),
        seconds => format!("{} minutes", seconds / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn holder(pid: u32, command: &str) -> Holder {
        Holder {
            pid,
            command: command.to_string(),
        }
    }

    #[test]
    fn only_update_and_inspections_wait_and_nothing_nested_does() {
        let runtime = |entries: &[(&str, &str)]| {
            let env = entries
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .chain([("HOME".into(), "/nonexistent".into())])
                .collect();
            crate::app::Runtime::from_env(&env, Path::new("/")).unwrap()
        };
        let plain = runtime(&[]);
        assert_eq!(limit("update", &plain), Some(UPDATE_LIMIT));
        for command in ["test", "doctor", "fetch"] {
            assert_eq!(limit(command, &plain), Some(INSPECTION_LIMIT));
        }
        for command in ["init", "push"] {
            assert_eq!(limit(command, &plain), None);
        }
        for nested in [("DOT_TEST", "1"), ("DOT_UPDATE_LOCK_TOKEN", "claim")] {
            assert_eq!(limit("update", &runtime(&[nested])), None, "{nested:?}");
        }
        for other in [("DOT_TEST", "0"), ("DOT_UPDATE_LOCK_TOKEN", "")] {
            let limit = limit("update", &runtime(&[other]));
            assert_eq!(limit, Some(UPDATE_LIMIT), "{other:?}");
        }
        assert_eq!(
            limit("test", &runtime(&[(LIMIT_ENV, "7")])),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            limit("test", &runtime(&[(LIMIT_ENV, "soon")])),
            Some(INSPECTION_LIMIT)
        );
    }

    #[test]
    fn notices_name_a_few_holders_and_count_the_rest() {
        let unknown = "a running dot test, doctor, or fetch";
        assert_eq!(name_inspections(&[]), unknown);
        assert_eq!(name_inspections(&[holder(3, "")]), unknown);
        assert_eq!(name_inspections(&[holder(3, "test")]), "dot test (pid 3)");
        let many: Vec<Holder> = (1..=5).map(|pid| holder(pid, "doctor")).collect();
        assert_eq!(
            name_inspections(&many),
            "dot doctor (pid 1), dot doctor (pid 2), dot doctor (pid 3) and 2 more"
        );
        assert_eq!(minutes(UPDATE_LIMIT), "10 minutes");
        assert_eq!(minutes(Duration::from_secs(2)), "2 seconds");
    }

    #[test]
    fn ancestors_are_this_process_and_its_parents_only() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let found = ancestors();
        let below = found.contains(&child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(found[0], std::process::id());
        assert_eq!(found[1], std::os::unix::process::parent_id());
        assert!(!below);
        assert!(!inside(&found, &[]));
        assert!(inside(
            &found,
            &[holder(1_999_999_999, ""), holder(found[1], "")]
        ));
        assert!(!inside(&found, &[holder(1_999_999_999, "")]));
    }

    #[test]
    fn every_spelling_of_a_home_has_one_turnstile() {
        let root = dot_test_support::TempDir::new("turnstile-alias").unwrap();
        let home = root.path().join("home");
        let alias = root.path().join("alias");
        std::fs::create_dir(&home).unwrap();
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        assert_eq!(
            Turnstile::open(&home).unwrap().path,
            Turnstile::open(&alias).unwrap().path
        );
    }

    /// An update blocks the turnstile however often inspections pass it, and
    /// none passes while it is blocked.
    #[test]
    fn the_turnstile_blocks_under_constant_traffic() {
        const PASSERS: usize = 8;
        const ROUNDS: usize = 20;

        let home = dot_test_support::TempDir::new("turnstile").unwrap();
        let turnstile = Turnstile::open(home.path()).unwrap();
        let (stop, inside_now, passed) = (
            AtomicBool::new(false),
            AtomicUsize::new(0),
            AtomicUsize::new(0),
        );
        std::thread::scope(|scope| {
            for _ in 0..PASSERS {
                scope.spawn(|| {
                    while !stop.load(Ordering::SeqCst) {
                        if let Ok(Some(_pass)) = turnstile.pass() {
                            inside_now.fetch_add(1, Ordering::SeqCst);
                            passed.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_micros(200));
                            inside_now.fetch_sub(1, Ordering::SeqCst);
                        }
                        // As short a way back as no real command has.
                        std::thread::sleep(Duration::from_millis(2));
                    }
                });
            }
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut problem = None;
            for round in 0..ROUNDS {
                // Every round meets traffic, also where one thread runs at a
                // time.
                let before = passed.load(Ordering::SeqCst);
                while passed.load(Ordering::SeqCst) < before + PASSERS && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let Ok(held) = turnstile.block(|| Instant::now() >= deadline) else {
                    problem = Some(format!("round {round}: never blocked"));
                    break;
                };
                if inside_now.load(Ordering::SeqCst) != 0 {
                    problem = Some(format!("round {round}: blocked beside a pass"));
                }
                let before = passed.load(Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(5));
                if passed.load(Ordering::SeqCst) != before {
                    problem = Some(format!("round {round}: passed while blocked"));
                }
                drop(held);
            }
            stop.store(true, Ordering::SeqCst);
            assert_eq!(problem, None);
        });
        assert!(passed.load(Ordering::SeqCst) >= ROUNDS * PASSERS);
    }
}
