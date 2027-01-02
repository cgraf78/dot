//! Process-wide operation serialization for one account.
//!
//! Two layers cooperate. The operation lock is an `flock` on
//! `<canonical HOME>/.local/state/dot/operation.lock`: mutating commands
//! (`update`, `init`, `push`) hold it exclusively and inspecting commands
//! (`test`, `doctor`, `fetch`) hold it shared, so inspections run beside
//! each other but never beside a mutation. Keying it by the canonical
//! HOME, never by `XDG_STATE_HOME`, means an XDG override cannot split
//! one account into two lock namespaces, and the kernel releases it when
//! a holder dies, so there is no stale state to reclaim. Who waits for
//! whom, and for how long, is [`crate::operation_turn`]'s business: this
//! module only takes the lock or refuses. The older
//! mkdir update lock below stays as the cross-version contract: a
//! previous release still holding it (including across the release
//! handoff exec, when the flock is briefly dropped) blocks every
//! operation here, and its owner record carries the handoff token.
//!
//! Uses `mkdir` atomicity, an owner record,
//! (`pid\t…/start\t…/token\t…`), lock/owner path resolution,
//! stale-claim-by-rename, the empty-guard protocol, and the 3-attempt
//! acquire loop are transliterated. Two deliberate replacements (same
//! rationale as `cleanup`):
//!
//! - Process identity uses the same two backends (procfs field 22,
//!   `ps -o lstart=`), read through std/`Command` — no change needed.
//! - Liveness probing uses native `kill(pid, 0)` through the existing Unix
//!   ABI dependency, avoiding a shell process on lock inspection.
//! - The lock TOKEN format differs (`pid.nanos.counter` instead of
//!   `$$.${SECONDS}.${RANDOM}`): tokens are opaque, and wall-clock
//!   seconds plus `$RANDOM` are weaker uniqueness than a monotonic
//!   counter plus nanoseconds.
//! - Signal-trap installation (`_dot_update_lock_install_traps`) is
//!   EXCLUDED: [`LockGuard`] releases on drop (RAII), which is strictly
//!   stronger than EXIT-trap release (it also covers early returns and
//!   panics). Process-level signal handling stays at the CLI boundary.
//! - `DOT_UPDATE_LOCK_TOKEN`/`DOT_UPDATE_LOCK_CRON_MODE` globals become
//!   explicit parameters and return values.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::errors::{Error, Result};
use crate::log::Log;

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Dot state directory name under the XDG state home: the shell
/// resolves the lock via `dot_xdg_path state "dot/update.lock.d"`,
/// so the `dot/` segment is part of the lock path contract, not a
/// caller choice.
pub const DOT_DIR_NAME: &str = "dot";
/// Lock directory name under the dot state dir.
pub const LOCK_DIR_NAME: &str = "update.lock.d";
/// Owner record file name inside the lock dir.
pub const OWNER_FILE_NAME: &str = "owner";
/// Reclaim-claim filename prefix (`owner.reclaim.<pid>.<nanos>.<n>`).
pub const CLAIM_PREFIX: &str = "owner.reclaim.";
/// Empty-lock guard directory name.
pub const GUARD_DIR_NAME: &str = "reclaim.d";
/// Seconds a lock may look half-initialized before reclaim.
pub const INITIALIZING_WINDOW_SECS: i64 = 5;
/// Acquire attempts before reporting busy (shell `while attempt < 3`).
pub const ACQUIRE_ATTEMPTS: u32 = 3;
/// Shell exit code when another valid owner holds the lock.
pub const EXIT_LOCK_BUSY: i32 = 75;

/// Lock directory under an already-resolved XDG state home:
/// `<state_dir>/dot/update.lock.d`.
///
/// Ports `_dot_update_lock_path` (`dot_xdg_path state
/// "dot/update.lock.d"`): the `dot/` segment and the `update.lock.d`
/// leaf are this module's contract, while resolving the state home
/// from the environment stays a caller concern (see [`acquire`]).
pub fn lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(DOT_DIR_NAME).join(LOCK_DIR_NAME)
}

/// Owner record inside a lock dir: `<lock_dir>/owner`.
///
/// Ports `_dot_update_lock_owner_file` (`printf '%s/owner\n' "$1"`).
pub fn owner_file(lock_dir: &Path) -> PathBuf {
    lock_dir.join(OWNER_FILE_NAME)
}

/// Validate the state-owned parent before treating it as the lock namespace.
/// In particular, never chmod through a `dot` symlink: it could change an
/// unrelated target before the lock operation has even begun.
#[cfg(unix)]
pub(crate) fn secure_parent(state_dir: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let parent = state_dir.join(DOT_DIR_NAME);
    match std::fs::symlink_metadata(&parent) {
        Ok(meta) => {
            if !meta.is_dir()
                || meta.file_type().is_symlink()
                || meta.uid() != crate::temp::current_uid().unwrap_or(u32::MAX)
            {
                return Err(Error::Io {
                    context: "lock state directory is unsafe",
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        parent.display().to_string(),
                    ),
                });
            }
            // The shell has always repaired a pre-existing, user-owned
            // state directory.  Keep that compatibility, but only after the
            // lstat above has ruled out a link or foreign owner.
            if meta.permissions().mode() & 0o077 != 0 {
                std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).map_err(
                    |source| Error::Io {
                        context: "lock could not secure its state directory",
                        source,
                    },
                )?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(state_dir).map_err(|source| Error::Io {
                context: "lock could not create its state directory",
                source,
            })?;
            match std::fs::create_dir(&parent) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return secure_parent(state_dir);
                }
                Err(source) => {
                    return Err(Error::Io {
                        context: "lock could not create its state directory",
                        source,
                    });
                }
            }
            // We created it, but still lstat before chmod so a concurrent
            // replacement cannot redirect permission changes through a link.
            let meta = std::fs::symlink_metadata(&parent).map_err(|source| Error::Io {
                context: "lock could not inspect its state directory",
                source,
            })?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(Error::Io {
                    context: "lock state directory is unsafe",
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        parent.display().to_string(),
                    ),
                });
            }
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).map_err(
                |source| Error::Io {
                    context: "lock could not secure its state directory",
                    source,
                },
            )?;
        }
        Err(source) => {
            return Err(Error::Io {
                context: "lock could not inspect its state directory",
                source,
            });
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn secure_parent(state_dir: &Path) -> Result<()> {
    let parent = state_dir.join(DOT_DIR_NAME);
    std::fs::create_dir_all(&parent).map_err(|source| Error::Io {
        context: "lock could not create its state directory",
        source,
    })?;
    Ok(())
}

/// Parsed owner record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    /// Owner process id.
    pub pid: u32,
    /// Process-start identity (`proc:<tick>` or `ps lstart` text).
    pub start: String,
    /// Opaque claim token minted at acquisition.
    pub token: String,
}

/// Read and validate an owner file. `None` means missing, unreadable,
/// or malformed — the caller treats all three as "no valid owner" and
/// proceeds to reclaim, exactly like the shell's `|| return 1` flow
/// (a corrupt owner file must never wedge updates forever).
pub fn read_owner(lock_dir: &Path) -> Option<Owner> {
    read_record(&owner_file(lock_dir))
}

fn read_record(path: &Path) -> Option<Owner> {
    parse_owner(&std::fs::read_to_string(path).ok()?)
}

/// Parse owner text: tab-separated `pid`/`start`/`token` lines.
/// Unknown keys are ignored; pid must be a positive integer without a
/// leading zero (shell `^[0-9]+$` — note: the lock path is stricter
/// than needed, pid 0 can never own a lock); start and token must be
/// non-empty.
pub fn parse_owner(text: &str) -> Option<Owner> {
    let mut pid: Option<u32> = None;
    let mut start: Option<&str> = None;
    let mut token: Option<&str> = None;
    for line in text.lines() {
        let (key, value) = line.split_once('\t')?;
        match key {
            "pid" => {
                if !crate::cleanup::valid_pid(value) {
                    return None;
                }
                // valid_pid excludes 0 and leading zeros; parse cannot
                // fail on what it accepted, but stay total anyway.
                pid = Some(value.parse().ok()?);
            }
            "start" if !value.is_empty() => start = Some(value),
            "token" if !value.is_empty() => token = Some(value),
            _ => {}
        }
    }
    Some(Owner {
        pid: pid?,
        start: start?.to_string(),
        token: token?.to_string(),
    })
}

/// Render an owner record byte-identical to the shell's `printf`s.
pub fn format_owner(owner: &Owner) -> String {
    format!(
        "pid\t{}\nstart\t{}\ntoken\t{}\n",
        owner.pid, owner.start, owner.token
    )
}

/// Mint a unique claim token. Opaque to readers; uniqueness comes from
/// pid plus nanosecond time plus a process-wide monotonic counter.
pub fn mint_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let n = TOKEN_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("{}.{nanos}.{n}", std::process::id())
}

/// Process-start identity for liveness comparison.
///
/// Selection mirrors `_dot_update_lock_process_start` exactly: a
/// `proc:`-prefixed expectation pins the procfs backend (a later PATH
/// change must not make a live process look stale); otherwise a full
/// `ps` answer wins (preserving locks from older generations); procfs
/// is the fallback only when no expectation constrains the backend.
pub fn process_start(pid: u32, expected: Option<&str>) -> Option<String> {
    process_start_typed(pid, expected).ok().flatten()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProbeFailure {
    Interrupted,
    Unknown,
}

fn process_start_typed(
    pid: u32,
    expected: Option<&str>,
) -> std::result::Result<Option<String>, ProbeFailure> {
    if expected.is_some_and(|text| text.starts_with("proc:")) {
        return Ok(process_start_proc(pid));
    }
    match process_start_ps_typed(pid) {
        Ok(Some(start)) => Ok(Some(start)),
        Ok(None) if expected.is_none() => Ok(process_start_proc(pid)),
        Ok(None) => Ok(None),
        Err(ProbeFailure::Interrupted) => Err(ProbeFailure::Interrupted),
        Err(ProbeFailure::Unknown) if expected.is_none() => process_start_proc(pid)
            .map(Some)
            .ok_or(ProbeFailure::Unknown),
        Err(error) => Err(error),
    }
}

/// Procfs backend: kernel start tick (field 22) of `/proc/<pid>/stat`.
/// Parsing mirrors the shell: split after the FINAL `)` (comm may
/// contain spaces or parens), then the 20th token of the remainder.
pub fn process_start_proc(pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = text.rsplit_once(") ")?.1;
    let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
    if fields.len() < 20 || !fields[19].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!("proc:{}", fields[19]))
}

/// `ps` backend: `ps -o lstart=` under C locale and UTC, trimmed of the
/// trailing newline exactly like command substitution (leading spaces,
/// if any, are preserved — both sides compare opaque strings).
/// Empty output means no such process (or a broken `ps`).
pub fn process_start_ps(pid: u32) -> Option<String> {
    process_start_ps_typed(pid).ok().flatten()
}

fn process_start_ps_typed(pid: u32) -> std::result::Result<Option<String>, ProbeFailure> {
    let mut command = Command::new("ps");
    command
        .arg("-o")
        .arg("lstart=")
        .arg("-p")
        .arg(pid.to_string())
        .env("LC_ALL", "C")
        .env("TZ", "UTC0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let output = crate::cleanup::run_session_output_typed(
        command,
        None,
        crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
        // Single-pid ps probe, no descendants: Detach skips the host-wide
        // completion scan; cancellation still takes the strict path.
        crate::cleanup::LingerPolicy::Detach,
    )
    .map_err(|error| match error {
        crate::cleanup::SessionOutputError::Interrupted(_) => ProbeFailure::Interrupted,
        crate::cleanup::SessionOutputError::Io(_)
        | crate::cleanup::SessionOutputError::TimedOut
        | crate::cleanup::SessionOutputError::CaptureLimit
        | crate::cleanup::SessionOutputError::CleanupIncomplete => ProbeFailure::Unknown,
    })?;
    if !output.status.success() {
        return Err(ProbeFailure::Unknown);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let trimmed = text.trim_end_matches('\n');
    if trimmed.is_empty() {
        return Err(ProbeFailure::Unknown);
    }
    Ok(Some(trimmed.to_string()))
}

/// Foreign-pid liveness through the native Unix signal-zero probe.
fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal zero performs permission/existence validation only and
    // does not deliver a signal. `pid` is a checked positive process id.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    // EPERM still proves that the process exists; we merely lack permission
    // to signal it.
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether a recorded owner still holds the lock: process alive AND
/// start identity unchanged (PID-reuse protection).
pub fn owner_is_active(owner: &Owner) -> bool {
    matches!(owner_activity(owner), OwnerActivity::Active)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OwnerActivity {
    Active,
    Stale,
    Unknown,
    Interrupted,
}

pub(crate) fn owner_activity(owner: &Owner) -> OwnerActivity {
    classify_owner_activity(
        owner,
        pid_alive(owner.pid),
        process_start_typed(owner.pid, Some(&owner.start)),
    )
}

fn classify_owner_activity(
    owner: &Owner,
    alive: bool,
    observed: std::result::Result<Option<String>, ProbeFailure>,
) -> OwnerActivity {
    if !alive {
        return OwnerActivity::Stale;
    }
    match observed {
        Ok(Some(start)) if start == owner.start => OwnerActivity::Active,
        Ok(Some(_)) | Ok(None) => OwnerActivity::Stale,
        Err(ProbeFailure::Interrupted) => OwnerActivity::Interrupted,
        Err(ProbeFailure::Unknown) => OwnerActivity::Unknown,
    }
}

/// File mtime as whole seconds since the epoch.
fn mtime_secs(path: &Path) -> Option<i64> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs() as i64)
}

/// Now as whole seconds since the epoch.
fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Whether a lock dir looks half-initialized (created within the last
/// 5 seconds): a crash between `mkdir` and the owner write. Signed
/// arithmetic mirrors `$((now - mtime < 5))` (future mtimes count).
pub fn is_initializing(lock_dir: &Path) -> bool {
    match mtime_secs(lock_dir) {
        Some(mtime) => now_secs() - mtime < INITIALIZING_WINDOW_SECS,
        None => false,
    }
}

/// Remove the owner file then the lock dir (best-effort rmdir, like the
/// shell: a recreated dir must not fail the releaser).
fn remove_dir(lock_dir: &Path) {
    let _ = std::fs::remove_file(owner_file(lock_dir));
    let _ = std::fs::remove_dir(lock_dir);
}

/// Atomic stale claim: rename the owner file aside under a unique name.
/// Only this claimant owns the moved file, so a second contender cannot
/// remove the directory out from under the first.
fn claim_file(source: &Path) -> Option<PathBuf> {
    if !is_plain_file(source) {
        return None;
    }
    // Build from the file name explicitly: claim names are
    // `owner.reclaim.<pid>.<nanos>.<n>` like the shell's.
    let mut name = source.file_name()?.to_os_string();
    name.push(format!(
        ".reclaim.{}.{}.{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0),
        TOKEN_COUNTER.fetch_add(1, Ordering::SeqCst),
    ));
    let claim = source.with_file_name(name);
    std::fs::rename(source, &claim).ok()?;
    Some(claim)
}

/// Regular file, not a symlink (shell `[[ -f … && ! -L … ]]`).
fn is_plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

/// What runs that were killed while they reclaimed left in a lock without an
/// owner record. `None` when the lock holds anything else, the record of a run
/// that has just taken it included: then it is not up for taking.
fn leftovers(lock_dir: &Path) -> Option<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(lock_dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(CLAIM_PREFIX) && name != GUARD_DIR_NAME {
            return None;
        }
        found.push(entry.path());
    }
    Some(found)
}

/// Claim the owner record, but only the judged one: another run can have
/// replaced it since the last look. Its record goes back. Until then the lock
/// has no owner but a fresh change time, which every other run takes for a lock
/// that is initializing.
fn claim_judged(owner: &Path, judged: Option<&Owner>) -> Option<PathBuf> {
    let claim = claim_file(owner)?;
    if !is_plain_file(&claim) {
        return None;
    }
    if read_record(&claim).as_ref() != judged {
        let _ = std::fs::rename(&claim, owner);
        return None;
    }
    Some(claim)
}

/// Reclaim a lock with a stale record. `judged` is the owner that was found
/// dead, or `None` when the record was not valid.
///
/// Asking whether an owner lives takes time, and another run can take the lock
/// over meanwhile. So only the judged record may go; with any other the lock is
/// busy.
fn reclaim_stale(lock_dir: &Path, judged: Option<&Owner>) -> bool {
    let owner = owner_file(lock_dir);
    // A record that is being written is not valid yet either, but it is young.
    if read_record(&owner).as_ref() != judged || (judged.is_none() && is_initializing(&owner)) {
        return false;
    }
    let Some(claim) = claim_judged(&owner, judged) else {
        return false;
    };
    if std::fs::remove_file(&claim).is_err() {
        return false;
    }
    let _ = std::fs::remove_dir(lock_dir);
    true
}

/// This process's own start identity for its owner record.
///
/// Procfs comes first here: it needs no child process, and unlike the `ps`
/// date its tick does not move when the clock is set. Readers follow the
/// record's own backend, so locks of either kind stay readable.
fn own_start() -> Result<String> {
    let pid = std::process::id();
    process_start_proc(pid)
        .or_else(|| process_start(pid, None))
        .ok_or_else(|| Error::Io {
            context: "lock could not identify its own process",
            source: std::io::Error::other("no process start identity"),
        })
}

/// Write the owner record with `0600` permissions and return the minted token,
/// or `None` when another run was first.
///
/// Creating the record is what takes the lock, not creating the directory: of
/// several runs that find the same abandoned directory only one can create it.
fn write_owner(lock_dir: &Path, start: &str) -> Result<Option<String>> {
    let owner = Owner {
        pid: std::process::id(),
        start: start.to_string(),
        token: mint_token(),
    };
    let path = owner_file(lock_dir);
    let failed = |source| Error::Io {
        context: "lock could not write its owner record",
        source,
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
            ) =>
        {
            return Ok(None);
        }
        Err(source) => return Err(failed(source)),
    };
    if let Err(source) = fill_owner(file, &owner) {
        let _ = std::fs::remove_file(&path);
        return Err(failed(source));
    }
    let current = settled_owner(lock_dir, CLAIM_PATIENCE);
    Ok((current.as_ref() == Some(&owner)).then_some(owner.token))
}

fn fill_owner(mut file: std::fs::File, owner: &Owner) -> std::io::Result<()> {
    std::io::Write::write_all(&mut file, format_owner(owner).as_bytes())
}

/// How long to wait for a record that another run is looking at. That takes two
/// renames and a read.
const CLAIM_PATIENCE: Duration = Duration::from_secs(1);

/// The owner that the lock names, for a run that has just written or still
/// holds the record.
///
/// Another run that found an older owner dead takes the record away for a
/// moment, sees that it is not the one it judged, and puts it back
/// ([`claim_judged`]). A run that took the gap for a lost lock would give up
/// while its record comes back, and then nobody has the lock.
///
/// The record can also be gone for good or name another run: a run that stood
/// still for seconds before it filled its record, on a host that slept for
/// example, has lost the lock, because another one took the empty record for a
/// damaged one.
fn settled_owner(lock_dir: &Path, patience: Duration) -> Option<Owner> {
    let path = owner_file(lock_dir);
    let deadline = Instant::now() + patience;
    loop {
        let missing = match std::fs::read_to_string(&path) {
            Ok(text) => return parse_owner(&text),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        if !missing || !lock_dir.exists() || Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Whether everything in the lock directory belongs to other runs of Dot.
fn holds_only_lock_files(lock_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(lock_dir) else {
        // The other run is done with it already.
        return !lock_dir.exists();
    };
    entries.flatten().all(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name == OWNER_FILE_NAME || name == GUARD_DIR_NAME || name.starts_with(CLAIM_PREFIX)
    })
}

/// Take a lock directory that has no owner record, or `None` when another run
/// was first.
fn take(lock_dir: &Path, start: &str) -> Result<Option<LockGuard>> {
    #[cfg(unix)]
    {
        // Tighten through a no-follow directory descriptor, never by
        // name: a lock directory swapped for a symlink after it was
        // judged must not redirect the chmod onto its target.
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        if let Ok(dir) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(lock_dir)
        {
            let _ = dir.set_permissions(std::fs::Permissions::from_mode(0o700));
        }
    }
    Ok(write_owner(lock_dir, start)?.map(|token| LockGuard {
        lock_dir: lock_dir.to_path_buf(),
        token,
        pid: std::process::id(),
        released: false,
    }))
}

/// An acquired update lock. Releases (verified: pid + token must still
/// match, so a stolen lock is never removed) on [`LockGuard::release`]
/// or best-effort on drop.
#[derive(Debug)]
pub struct LockGuard {
    lock_dir: PathBuf,
    token: String,
    pid: u32,
    released: bool,
}

impl LockGuard {
    /// Lock directory this guard owns.
    pub fn lock_dir(&self) -> &Path {
        &self.lock_dir
    }

    /// Claim token minted at acquisition.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Verified release: re-read the owner and only remove when pid and
    /// token still match this guard (shell `_dot_update_lock_release`).
    /// Removal failures warn through `log` into `warn_sink`.
    /// Returns true when this run held the lock and has let go of it, also when
    /// another one has taken the directory over since. An unknown file that
    /// keeps the directory counts as a failure, although the record is gone.
    pub fn release(mut self, log: &Log, warn_sink: &mut dyn std::io::Write) -> bool {
        let released = self.give_up(CLAIM_PATIENCE);
        if !released {
            log.warn(
                warn_sink,
                &format!(
                    "  warning: unable to remove dot update lock state: {}",
                    self.lock_dir.display()
                ),
            );
        }
        self.released = true;
        released
    }

    /// Remove this guard's record and the lock directory.
    fn give_up(&self, patience: Duration) -> bool {
        loop {
            match settled_owner(&self.lock_dir, patience) {
                Some(found) if found.pid == self.pid && found.token == self.token => {}
                _ => return false,
            }
            match std::fs::remove_file(owner_file(&self.lock_dir)) {
                Ok(()) => break,
                // Taken away since it was read.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return false,
            }
        }
        // The record was the lock. From here on another run can take the
        // directory over, and can even have finished with it already.
        match std::fs::remove_dir(&self.lock_dir) {
            Ok(()) => true,
            Err(error) => match error.kind() {
                std::io::ErrorKind::NotFound => true,
                std::io::ErrorKind::DirectoryNotEmpty => holds_only_lock_files(&self.lock_dir),
                _ => false,
            },
        }
    }

    /// Whether the lock file still names this guard's token.
    pub fn is_current(&self) -> bool {
        read_owner(&self.lock_dir)
            .is_some_and(|owner| owner.pid == self.pid && owner.token == self.token)
    }
}

impl Drop for LockGuard {
    /// Best-effort silent release for early returns and panics (the
    /// RAII replacement for EXIT-trap release). Verification still
    /// applies: never remove a lock that no longer names us.
    fn drop(&mut self) {
        if self.released {
            return;
        }
        if let Some(owner) = read_owner(&self.lock_dir) {
            if owner.pid == self.pid && owner.token == self.token {
                remove_dir(&self.lock_dir);
            }
        }
    }
}

/// Re-enter a lock already owned by this process under `token`
/// (shell `_dot_update_lock_reenter`, minus trap installation which
/// [`LockGuard`] drop makes redundant). Returns a guard on success.
///
/// This is a cross-version contract: a release handoff ([`crate::handoff`])
/// execs the newly installed Dot, which re-enters an owner record the
/// previous release wrote. Keep the lock path, owner format, and token
/// variable compatible across releases, or the continuation reports the
/// lock busy after the first half already ended.
pub fn try_reenter(lock_dir: &Path, token: &str) -> Option<LockGuard> {
    if token.is_empty() {
        return None;
    }
    let owner = read_owner(lock_dir)?;
    if owner.pid != std::process::id() || owner.token != token {
        return None;
    }
    let start = process_start(std::process::id(), Some(&owner.start))?;
    if start != owner.start {
        return None;
    }
    Some(LockGuard {
        lock_dir: lock_dir.to_path_buf(),
        token: token.to_string(),
        pid: std::process::id(),
        released: false,
    })
}

/// Acquire the process-wide update lock under `state_dir`
/// (`<state_dir>/dot/update.lock.d`), creating parents as needed.
///
/// `state_dir` is the already-resolved XDG state home (the `$XDG_STATE_HOME`
/// the shell's `_dot_update_lock_path` resolves via
/// `dot_xdg_path state "dot/update.lock.d"`): env lookup is a caller
/// concern, path SUFFIX is this module's contract. Full
/// fallback resolution (`xdg::path`) belongs to the CLI slice that
/// wires real argv/env; tests pass an isolated XDG root directly.
///
/// - `cron` selects cron mode: busy warnings are suppressed (stderr
///   stays silent) exactly like `--cron`.
/// - `prior_token` re-enters a lock this process already holds.
/// - `log` renders the busy/initializing warnings (never quiet-gated —
///   `_warn` semantics) into `warn`, which callers bind to real stderr.
///
/// Returns [`LockGuard`] on success, [`Error::LockBusy`] (already
/// warned, unless cron) when another valid owner is active, or an
/// [`Error::Io`] when the lock path itself is unusable.
pub fn acquire(
    state_dir: &Path,
    cron: bool,
    log: &Log,
    prior_token: Option<&str>,
    warn_sink: &mut dyn std::io::Write,
) -> Result<LockGuard> {
    let lock_dir = lock_path(state_dir);
    secure_parent(state_dir)?;
    if let Some(token) = prior_token {
        if let Some(guard) = try_reenter(&lock_dir, token) {
            return Ok(guard);
        }
    }

    let start = own_start()?;
    let running = || "  warning: dot update already running".to_string();
    // Every busy answer is said once, except to cron.
    let mut busy = |message: String| {
        if !cron {
            log.warn(warn_sink, &message);
        }
        // Only `update` and `init` take this lock.
        Error::LockBusy {
            message,
            holder: LockHolder::Mutation,
            pid: None,
        }
    };
    for _ in 0..ACQUIRE_ATTEMPTS {
        match std::fs::create_dir(&lock_dir) {
            Ok(()) => {
                return match take(&lock_dir, &start) {
                    Ok(Some(guard)) => Ok(guard),
                    Ok(None) => Err(busy(running())),
                    Err(err) => {
                        // Stays when another run has put its record there.
                        let _ = std::fs::remove_dir(&lock_dir);
                        Err(err)
                    }
                };
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(Error::Io {
                    context: "lock could not create its directory",
                    source,
                });
            }
        }

        if !lock_dir.is_dir() || lock_dir.is_symlink() {
            log.warn(
                warn_sink,
                &format!(
                    "  warning: dot update lock path is not a directory: {}",
                    lock_dir.display()
                ),
            );
            return Err(Error::Io {
                context: "dot update lock path is not a directory",
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    lock_dir.display().to_string(),
                ),
            });
        }

        let judged = read_owner(&lock_dir);
        if let Some(owner) = &judged {
            match owner_activity(owner) {
                OwnerActivity::Active => {
                    return Err(busy(format!(
                        "  warning: dot update already running (pid {})",
                        owner.pid
                    )));
                }
                OwnerActivity::Stale => {}
                OwnerActivity::Interrupted => {
                    return Err(Error::Io {
                        context: "update lock owner probe interrupted",
                        source: std::io::ErrorKind::Interrupted.into(),
                    });
                }
                OwnerActivity::Unknown => {
                    return Err(Error::Io {
                        context: "update lock owner identity is unavailable",
                        source: std::io::Error::other("could not verify the live lock owner"),
                    });
                }
            }
        } else if is_initializing(&lock_dir) {
            return Err(busy(
                "  warning: dot update lock is initializing".to_string(),
            ));
        } else if std::fs::symlink_metadata(owner_file(&lock_dir)).is_err() {
            // Its run was killed before it wrote its record. Removing the
            // directory by name could hit the new one of a faster run, so it
            // is taken as it is.
            let Some(old) = leftovers(&lock_dir) else {
                return Err(busy(running()));
            };
            let Some(guard) = take(&lock_dir, &start)? else {
                return Err(busy(running()));
            };
            for path in old {
                let _ = std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir(&path));
            }
            return Ok(guard);
        }

        if !reclaim_stale(&lock_dir, judged.as_ref()) {
            return Err(busy(running()));
        }
    }
    Err(busy(running()))
}

/// Operation lock file name under the dot state dir.
pub const OPERATION_LOCK_NAME: &str = "operation.lock";

/// How an operation holds the account lock: inspections share it with
/// each other, mutations exclude every other operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperationMode {
    /// `test`, `doctor`, and `fetch`: run beside other inspections.
    Shared,
    /// `update`, `init`, and `push`: run beside nothing else.
    Exclusive,
}

/// What kind of operation holds a lock that refused another one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockHolder {
    /// One or more of `test`, `doctor`, and `fetch`.
    Inspection,
    /// One `update`, `init`, or `push`.
    Mutation,
    /// Nobody yet: an update waits for its turn and goes first.
    WaitingUpdate,
}

/// One operation that holds the lock, as it signed the lock file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Holder {
    pub(crate) pid: u32,
    /// Command word (`test`, `update`); empty in an older release's record.
    pub(crate) command: String,
}

/// Operation lock file for a HOME: `<home>/.local/state/dot/operation.lock`.
///
/// The path deliberately ignores `XDG_STATE_HOME`. The lock guards the
/// account's repositories and links, which live under HOME; keying it by
/// an overridable state root let two runs of one account take different
/// locks by exporting different values.
pub fn operation_lock_path(home: &Path) -> PathBuf {
    home.join(".local")
        .join("state")
        .join(DOT_DIR_NAME)
        .join(OPERATION_LOCK_NAME)
}

/// An acquired operation lock. Dropping it closes the descriptor, which
/// is what releases the `flock`; the file itself stays, because unlinking
/// it would let a waiter lock a fresh inode beside a holder of the old.
#[derive(Debug)]
pub struct OperationGuard {
    // Held only so dropping the guard closes it and releases the flock;
    // `None` for a re-entered claim the outer guard owns.
    #[allow(dead_code)]
    file: Option<std::fs::File>,
    path: PathBuf,
    mode: OperationMode,
}

impl Drop for OperationGuard {
    /// Clear the holder record so a later refusal never names this
    /// process for a lock shared holders now hold. The flock itself
    /// releases when the descriptor closes after this runs.
    fn drop(&mut self) {
        let Some(file) = &self.file else {
            return;
        };
        match self.mode {
            OperationMode::Exclusive => {
                if operation_holder(file) == Some(std::process::id()) {
                    let _ = file.set_len(0);
                }
            }
            OperationMode::Shared => {
                append_record(file, &format!("{ENDED_RECORD}\t{}\n", std::process::id()));
            }
        }
    }
}

impl OperationGuard {
    /// Lock file this guard holds.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Mode this guard holds the lock in.
    pub fn mode(&self) -> OperationMode {
        self.mode
    }
}

/// First word of the line with which an inspection signs the lock file, and
/// of the one with which it signs off. Several inspections write to the same
/// file, so each only ever appends; the next mutation empties it.
const INSPECTION_RECORD: &str = "inspection";
/// See [`INSPECTION_RECORD`].
const ENDED_RECORD: &str = "ended";

/// Size at which an inspection that is alone empties the lock file before it
/// signs, for an account that is inspected often and never updated.
const RECORDS_MAX_BYTES: u64 = 16 * 1024;
/// Most that a reader takes in: more than overlapping inspections leave.
const RECORDS_READ_BYTES: u64 = 1024 * 1024;

/// Add one line to the lock file. Best-effort: the records only name holders,
/// the flock is what counts. The descriptor is in append mode, so lines of
/// concurrent inspections never overwrite each other.
fn append_record(file: &std::fs::File, line: &str) {
    use std::io::Write as _;
    let mut file = file;
    let _ = file.write_all(line.as_bytes());
}

/// The start of process `pid` as the records hold it: a killed holder leaves
/// its record, and its number can belong to any other process later.
fn recorded_start(pid: u32) -> String {
    crate::cleanup::parent_and_start(pid).map_or_else(|| "-".to_string(), |(_, start)| start)
}

/// Whether the process that wrote a record is still the one with its number.
fn signed_by_live(pid: u32, start: &str) -> bool {
    i32::try_from(pid).is_ok_and(crate::cleanup::alive) && recorded_start(pid) == start
}

fn record_inspection(file: &std::fs::File, command: &str) {
    let pid = std::process::id();
    append_record(
        file,
        &format!(
            "{INSPECTION_RECORD}\t{pid}\t{}\t{command}\n",
            recorded_start(pid)
        ),
    );
}

/// Empty a large lock file, which only a moment without any other holder
/// allows: the records of running inspections must stay.
fn trim_records(file: &std::fs::File) {
    use std::os::unix::io::AsRawFd as _;

    if file
        .metadata()
        .is_ok_and(|meta| meta.len() <= RECORDS_MAX_BYTES)
    {
        return;
    }
    // SAFETY: `file` owns a valid descriptor for both calls, and flock only
    // changes the advisory lock associated with it.
    unsafe {
        if libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 {
            let _ = file.set_len(0);
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Text of the lock file of `home`; empty when there is none to read.
fn read_records(home: &Path) -> String {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let canonical = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let mut bytes = Vec::new();
    // Never create, follow, or block on what another program put there.
    if let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(operation_lock_path(&canonical))
    {
        let _ = file.take(RECORDS_READ_BYTES).read_to_end(&mut bytes);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Inspections that signed the lock file of `home` and neither signed off nor
/// died. An older release signs nothing, so an empty answer proves nothing.
pub(crate) fn inspections(home: &Path) -> Vec<Holder> {
    parse_inspections(&read_records(home))
        .into_iter()
        .filter(|(holder, start)| signed_by_live(holder.pid, start))
        .map(|(holder, _)| holder)
        .collect()
}

/// The mutation that signed the lock file of `home` and still runs. Older
/// releases sign without a start, which matches no process here.
pub(crate) fn mutation(home: &Path) -> Option<u32> {
    let text = read_records(home);
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('\t'))
    };
    let pid = field("pid")?.parse().ok()?;
    signed_by_live(pid, field("start")?).then_some(pid)
}

/// The mutation that holds the lock of `home`, and for how many seconds at `now`:
/// it signs the file once, when it takes the lock, and nobody else writes there
/// while it runs. `None` when none runs or its time is not known.
pub(crate) fn mutation_age(home: &Path, now: i64) -> Option<(u32, i64)> {
    let canonical = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let pid = mutation(home)?;
    let signed = std::fs::symlink_metadata(operation_lock_path(&canonical))
        .and_then(|meta| meta.modified())
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let signed = i64::try_from(signed.as_secs()).ok()?;
    Some((pid, now.saturating_sub(signed)))
}

/// The mutation that has held the lock of `home` for longer than any healthy one
/// does, with its age like [`mutation_age`].
pub(crate) fn hung_mutation(home: &Path, now: i64) -> Option<(u32, i64)> {
    mutation_age(home, now).filter(|(_, age)| *age > crate::update_status::CRON_STALE_AFTER_SECS)
}

/// The inspections in the text of a lock file that did not sign off, each with
/// its recorded start.
fn parse_inspections(text: &str) -> Vec<(Holder, String)> {
    let mut found: Vec<(Holder, String)> = Vec::new();
    for line in text.lines() {
        let mut fields = line.split('\t');
        let (Some(kind), Some(Ok(pid))) = (fields.next(), fields.next().map(str::parse::<u32>))
        else {
            continue;
        };
        // One process holds the lock once; a later line replaces its earlier.
        if kind == INSPECTION_RECORD || kind == ENDED_RECORD {
            found.retain(|(holder, _)| holder.pid != pid);
        }
        if kind == INSPECTION_RECORD && pid != 0 {
            let start = fields.next().unwrap_or_default().to_string();
            let command = fields.next().unwrap_or_default().to_string();
            found.push((Holder { pid, command }, start));
        }
    }
    found
}

/// Holder record an exclusive operation leaves in the lock file so a
/// refused run can name the process it is waiting on. Shared holders sign
/// with [`INSPECTION_RECORD`] instead; a record naming a dead process is
/// simply stale.
pub(crate) fn operation_holder(file: &std::fs::File) -> Option<u32> {
    use std::os::unix::fs::FileExt as _;
    let mut buf = [0u8; 128];
    let read = file.read_at(&mut buf, 0).ok()?;
    let text = std::str::from_utf8(&buf[..read]).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("pid\t"))
        .and_then(|pid| pid.parse().ok())
        .filter(|pid| *pid != 0)
}

fn record_operation_holder(file: &std::fs::File) {
    let _ = file.set_len(0);
    let pid = std::process::id();
    append_record(
        file,
        &format!("pid\t{pid}\nstart\t{}\n", recorded_start(pid)),
    );
}

/// What kind of operation holds the lock that just refused `file` in
/// `mode`. Inspections leave no record, but only they let a second shared
/// lock in, so taking one tells them from a mutation. It is given back at
/// once; a mutation starting in that instant waits out its grace period.
fn refusing_holder(file: &std::fs::File, mode: OperationMode) -> LockHolder {
    use std::os::unix::io::AsRawFd as _;

    // Inspections never refuse each other.
    if mode == OperationMode::Shared {
        return LockHolder::Mutation;
    }
    // SAFETY: `file` owns a valid descriptor for both calls, and flock only
    // changes the advisory lock associated with it.
    unsafe {
        if libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 {
            return LockHolder::Mutation;
        }
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
    LockHolder::Inspection
}

/// The mkdir update lock a previous release may still hold, judged from
/// the state roots it could have used. `Some(pid)` when a live owner (or
/// a half-initialized directory) blocks this operation; a stale record
/// blocks nothing, exactly as the update lock's own reclaim treats it.
fn legacy_blocker(
    home_state: &Path,
    legacy_state: &Path,
    prior_token: Option<&str>,
) -> Option<Option<u32>> {
    let mut candidates = vec![lock_path(legacy_state)];
    let home_lock = lock_path(home_state);
    if !candidates.contains(&home_lock) {
        candidates.push(home_lock);
    }
    for lock_dir in candidates {
        match read_owner(&lock_dir) {
            Some(owner) => {
                // Our own claim, re-entered across the release handoff
                // or a nested in-process run, blocks nothing.
                if owner.pid == std::process::id()
                    && prior_token.is_some_and(|token| token == owner.token)
                {
                    continue;
                }
                if owner_activity(&owner) != OwnerActivity::Stale {
                    return Some(Some(owner.pid));
                }
            }
            None => {
                if lock_dir.is_dir() && !lock_dir.is_symlink() && is_initializing(&lock_dir) {
                    return Some(None);
                }
            }
        }
    }
    None
}

/// Open a lock file of this account, creating it when missing. It must be an
/// ordinary file of this user with one name: anything else could be locked or
/// written through by somebody else.
pub(crate) fn open_lock_file(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|source| Error::Io {
            context: "operation lock could not open its file",
            source,
        })?;
    let meta = file.metadata().map_err(|source| Error::Io {
        context: "operation lock could not inspect its file",
        source,
    })?;
    if !meta.is_file()
        || meta.uid() != crate::temp::current_uid().unwrap_or(u32::MAX)
        || meta.nlink() != 1
    {
        return Err(Error::Io {
            context: "operation lock file is unsafe",
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                path.display().to_string(),
            ),
        });
    }
    Ok(file)
}

/// Acquire the account operation lock for `home` in `mode`, fail-fast.
///
/// `legacy_state` is the resolved XDG state home, consulted only for a
/// previous release's mkdir update lock. `quiet` suppresses the busy
/// warning (cron). `prior_token` is the handoff claim this process may
/// already hold. Refusal is [`Error::LockBusy`], already warned unless
/// quiet; the caller maps it to exit 75.
pub fn acquire_operation(
    home: &Path,
    legacy_state: &Path,
    mode: OperationMode,
    quiet: bool,
    log: &Log,
    prior_token: Option<&str>,
    warn_sink: &mut dyn std::io::Write,
) -> Result<OperationGuard> {
    let result = OperationClaim {
        home,
        legacy_state,
        mode,
        command: "",
        prior_token,
    }
    .take(OPERATION_GRACE);
    if let (false, Err(Error::LockBusy { message, .. })) = (quiet, &result) {
        log.warn(warn_sink, message);
    }
    result
}

/// How long a claim for the operation lock tries before it is refused.
///
/// A holder that forks a child duplicates the lock descriptor until exec
/// closes it, so a run starting in the microseconds after the holder released
/// can still see the lock taken.
pub(crate) const OPERATION_GRACE: Duration = Duration::from_millis(250);

/// One operation's claim to the account lock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OperationClaim<'a> {
    /// Account whose lock it is.
    pub(crate) home: &'a Path,
    /// Resolved XDG state home, for a previous release's mkdir lock.
    pub(crate) legacy_state: &'a Path,
    pub(crate) mode: OperationMode,
    /// Command word an inspection signs with.
    pub(crate) command: &'a str,
    /// Handoff claim this process may already hold.
    pub(crate) prior_token: Option<&'a str>,
}

impl OperationClaim<'_> {
    /// The process of an update that holds the lock of older releases, which
    /// every update takes as well: `Some(None)` when its process is not known
    /// yet. Asking takes nothing. On some platforms it starts a `ps`.
    pub(crate) fn older_update(&self) -> Option<Option<u32>> {
        let home = std::fs::canonicalize(self.home).unwrap_or_else(|_| self.home.to_path_buf());
        let home_state = home.join(".local").join("state");
        legacy_blocker(&home_state, self.legacy_state, self.prior_token)
    }

    /// Take the lock within `grace`, or say who holds it. Prints nothing.
    pub(crate) fn take(&self, grace: Duration) -> Result<OperationGuard> {
        take_operation(self, grace, 0)
    }
}

fn take_operation(
    claim: &OperationClaim<'_>,
    grace: Duration,
    attempt: u32,
) -> Result<OperationGuard> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::io::AsRawFd as _;

    let OperationClaim {
        home,
        legacy_state,
        mode,
        command,
        prior_token,
    } = *claim;
    let unsafe_home = |context: &'static str| Error::Io {
        context,
        source: std::io::Error::new(std::io::ErrorKind::InvalidInput, home.display().to_string()),
    };
    if !home.is_absolute() || home.as_os_str().as_bytes().is_empty() {
        return Err(unsafe_home("operation lock needs an absolute HOME"));
    }
    // Canonicalize so aliased spellings of one HOME (a symlinked home
    // directory, `..` components) share one lock file. A HOME that does
    // not exist yet keeps its spelling; creating the state tree below
    // is what the update lock has always done for a fresh account.
    let canonical = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let home_state = canonical.join(".local").join("state");
    secure_parent(&home_state)?;
    let path = operation_lock_path(&canonical);
    let file = open_lock_file(&path)?;
    if mode == OperationMode::Shared {
        trim_records(&file);
    }
    let operation = match mode {
        OperationMode::Shared => libc::LOCK_SH,
        OperationMode::Exclusive => libc::LOCK_EX,
    };
    // Refusal comes after a short grace (see `OPERATION_GRACE`). A handoff
    // continuation re-acquiring the
    // exclusive lock its first half dropped at exec waits longer: an
    // inspection that grabbed the shared lock in that gap refuses
    // itself on the mkdir owner below and drops it at once, and the
    // continuation must not fail a half-finished update over it.
    let reentering = mode == OperationMode::Exclusive
        && prior_token.is_some_and(|token| {
            [lock_path(legacy_state), lock_path(&home_state)]
                .iter()
                .filter_map(|dir| read_owner(dir))
                .any(|owner| owner.pid == std::process::id() && owner.token == token)
        });
    let deadline = Instant::now()
        + if reentering {
            Duration::from_secs(2)
        } else {
            grace
        };
    loop {
        // SAFETY: `file` owns a valid descriptor for the call, and flock
        // only associates the requested advisory lock with it.
        if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(Error::Io {
                context: "operation lock could not be taken",
                source: error,
            });
        }
        if reentering && operation_holder(&file) == Some(std::process::id()) {
            // This process already holds it (a nested in-process run):
            // the outer guard owns the descriptor, this one owns
            // nothing and releases nothing.
            return Ok(OperationGuard {
                file: None,
                path,
                mode,
            });
        }
        if Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        let holder = refusing_holder(&file, mode);
        // The record is a mutation's. Beside inspections it is the leftover
        // of a killed one and would name the wrong process.
        let pid = operation_holder(&file).filter(|_| holder == LockHolder::Mutation);
        let message = match pid {
            Some(pid) => format!("  warning: another dot operation is already running (pid {pid})"),
            None => "  warning: another dot operation is already running".to_string(),
        };
        return Err(Error::LockBusy {
            message,
            holder,
            pid,
        });
    }

    // The flock is ours; a previous release holding only the mkdir lock
    // (or this run's own first half, across the handoff exec) must
    // still block an inspection and a push, which take no mkdir lock.
    if let Some(blocker) = legacy_blocker(&home_state, legacy_state, prior_token) {
        let message = match blocker {
            Some(pid) => format!("  warning: dot update already running (pid {pid})"),
            None => "  warning: dot update lock is initializing".to_string(),
        };
        return Err(Error::LockBusy {
            message,
            holder: LockHolder::Mutation,
            pid: blocker,
        });
    }

    if mode == OperationMode::Exclusive {
        record_operation_holder(&file);
    }
    // The lock is the inode, not the name: if the file was unlinked or
    // replaced while it was being taken, this descriptor locks an
    // orphan nobody else will open, and the next run would lock the
    // replacement beside us. Reopen the live name instead. Bounded:
    // a name that keeps being replaced is an error, not a spin.
    let live = std::fs::symlink_metadata(&path).is_ok_and(|meta| {
        meta.dev() == file.metadata().map(|m| m.dev()).unwrap_or(0)
            && meta.ino() == file.metadata().map(|m| m.ino()).unwrap_or(0)
    });
    if !live {
        drop(file);
        if attempt >= 10 {
            return Err(Error::Io {
                context: "operation lock file keeps being replaced",
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    path.display().to_string(),
                ),
            });
        }
        return take_operation(claim, grace, attempt + 1);
    }
    // Only now: a line in an orphaned file would name nobody to anybody.
    if mode == OperationMode::Shared {
        record_inspection(&file, command);
    }
    Ok(OperationGuard {
        file: Some(file),
        path,
        mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_probe_runs_without_host_process_snapshot() {
        crate::cleanup::reset_global_process_snapshot_calls();
        let probe = process_start_ps_typed(std::process::id());
        assert!(probe.ok().flatten().is_some());
        assert_eq!(
            crate::cleanup::global_process_snapshot_calls(),
            0,
            "single-pid ps probe must not pay a host-wide /proc walk"
        );
    }

    fn test_log() -> Log {
        Log::new(false, false)
    }

    #[test]
    fn lock_paths_are_pure_suffixes() {
        let state = Path::new("/tmp/example-state");
        assert_eq!(
            lock_path(state),
            Path::new("/tmp/example-state/dot/update.lock.d")
        );
        assert_eq!(
            owner_file(&lock_path(state)),
            Path::new("/tmp/example-state/dot/update.lock.d/owner")
        );
    }

    #[test]
    fn inspections_sign_the_lock_file_and_sign_off() {
        let names = |text: &str| -> Vec<(u32, String)> {
            parse_inspections(text)
                .into_iter()
                .map(|(holder, _)| (holder.pid, holder.command))
                .collect()
        };
        assert!(names("").is_empty());
        // A mutation's record, damaged lines, and unknown words name nobody.
        assert!(
            names("pid\t12\ninspection\ninspection\tx\t1\ttest\nother\t5\t1\ttest\n").is_empty()
        );
        assert!(names("inspection\t0\t1\ttest\n").is_empty());
        assert_eq!(
            names("inspection\t5\t1\ttest\ninspection\t6\t1\tdoctor\nended\t5\n"),
            [(6, "doctor".to_string())]
        );
        // A number used again belongs to its latest owner.
        assert_eq!(
            names("inspection\t5\t1\ttest\nended\t5\ninspection\t5\t2\tfetch\n"),
            [(5, "fetch".to_string())]
        );
    }

    /// The operation lock is free for a moment while an update replaces its own
    /// program. An inspection that takes it then gives it back only after it has
    /// seen the other lock, which can last longer than the grace of a first try.
    #[test]
    fn an_update_that_replaced_its_program_waits_for_an_inspection_in_between() {
        let home = dot_test_support::TempDir::new("op-handoff-gap").unwrap();
        let state = home.path().join(".local/state");
        let first_half = acquire(&state, false, &test_log(), None, &mut Vec::new()).unwrap();
        let inspection = open_lock_file(&operation_lock_path(home.path())).unwrap();
        // SAFETY: `inspection` owns the descriptor for the call.
        let locked = unsafe {
            libc::flock(
                std::os::fd::AsRawFd::as_raw_fd(&inspection),
                libc::LOCK_SH | libc::LOCK_NB,
            )
        };
        assert_eq!(locked, 0);
        let claim = OperationClaim {
            home: home.path(),
            legacy_state: &state,
            mode: OperationMode::Exclusive,
            command: "update",
            prior_token: Some(first_half.token()),
        };
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(3 * OPERATION_GRACE);
                drop(inspection);
            });
            assert!(claim.take(OPERATION_GRACE).is_ok());
        });
    }

    #[test]
    fn the_lock_file_names_running_inspections_and_stays_small() {
        let home = dot_test_support::TempDir::new("op-records").unwrap();
        let claim = OperationClaim {
            home: home.path(),
            legacy_state: home.path(),
            mode: OperationMode::Shared,
            command: "test",
            prior_token: None,
        };
        let own = Holder {
            pid: std::process::id(),
            command: "test".to_string(),
        };
        assert!(inspections(home.path()).is_empty());
        let guard = claim.take(OPERATION_GRACE).unwrap();
        assert_eq!(inspections(home.path()), std::slice::from_ref(&own));
        drop(guard);
        assert!(inspections(home.path()).is_empty());
        // Whoever was killed is not named, also not when another process has
        // its number now.
        let path = operation_lock_path(home.path());
        let dead = "inspection\t1999999999\t1\ttest\n";
        let reused = format!("inspection\t{}\t1\ttest\n", own.pid);
        std::fs::write(&path, format!("{dead}{reused}")).unwrap();
        assert!(inspections(home.path()).is_empty());
        std::fs::write(&path, format!("pid\t{}\nstart\t1\n", own.pid)).unwrap();
        assert_eq!(mutation(home.path()), None);
        // A large file starts again, but never under a running inspection.
        let guard = claim.take(OPERATION_GRACE).unwrap();
        let mut large = std::fs::read_to_string(&path).unwrap();
        large.push_str(&dead.repeat(1000));
        std::fs::write(&path, &large).unwrap();
        let second = claim.take(OPERATION_GRACE).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > RECORDS_MAX_BYTES);
        assert_eq!(inspections(home.path()), std::slice::from_ref(&own));
        drop(second);
        drop(guard);
        // Another test that starts a program holds a copy of the descriptor
        // until the exec. The next inspection then trims the file.
        let deadline = Instant::now() + Duration::from_secs(60);
        let guard = loop {
            let guard = claim.take(OPERATION_GRACE).unwrap();
            assert_eq!(inspections(home.path()), std::slice::from_ref(&own));
            if std::fs::metadata(&path).unwrap().len() < 100 {
                break guard;
            }
            assert!(Instant::now() < deadline, "never trimmed");
        };
        // A mutation begins with an empty file of its own.
        drop(guard);
        let exclusive = OperationClaim {
            mode: OperationMode::Exclusive,
            ..claim
        };
        let guard = exclusive.take(OPERATION_GRACE).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(&format!("pid\t{}\nstart\t", own.pid)));
        assert_eq!(text.lines().count(), 2, "{text}");
        assert_eq!(mutation(home.path()), Some(own.pid));
        drop(guard);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    #[test]
    fn owner_round_trip() {
        let owner = Owner {
            pid: 123,
            start: "proc:456".to_string(),
            token: "123.456.0".to_string(),
        };
        assert_eq!(
            format_owner(&owner),
            "pid\t123\nstart\tproc:456\ntoken\t123.456.0\n"
        );
        assert_eq!(parse_owner(&format_owner(&owner)), Some(owner));
    }

    #[test]
    fn uncertain_or_interrupted_live_owner_probe_never_authorizes_reclaim() {
        let owner = Owner {
            pid: 123,
            start: "legacy ps identity".to_string(),
            token: "token".to_string(),
        };

        assert_eq!(
            classify_owner_activity(&owner, true, Err(ProbeFailure::Interrupted)),
            OwnerActivity::Interrupted
        );
        assert_eq!(
            classify_owner_activity(&owner, true, Err(ProbeFailure::Unknown)),
            OwnerActivity::Unknown
        );
        assert_eq!(
            classify_owner_activity(&owner, false, Err(ProbeFailure::Unknown)),
            OwnerActivity::Stale
        );
    }

    #[test]
    fn interrupted_legacy_owner_probe_preserves_the_live_lock() {
        const HELPER: &str = "DOT_UPDATE_LOCK_INTERRUPTED_PS_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "update_lock::tests::interrupted_legacy_owner_probe_preserves_the_live_lock",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "interrupted owner-probe helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let scratch = dot_test_support::TempDir::new("lock-interrupted-ps").unwrap();
        let bin = scratch.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let ready = scratch.path().join("ps.ready");
        let ps = bin.join("ps");
        // The readiness probe exits before touching the ready marker. The
        // probe ignores TERM, so it bounds itself: at least 120s, twice the
        // 60s that `acquire` gets below, so an `acquire` that waited it out
        // still fails, yet a helper that panicked before reaping it leaves
        // nothing behind. PATH will hold only this `ps`, so `sleep` is
        // resolved off the ambient PATH now and baked in.
        let sleep = dot_test_support::real_tool("sleep");
        dot_test_support::publish_fixture_script(
            &ps,
            &format!(
                ": >'{}'\ntrap '' TERM\ni=0\nwhile [ \"$i\" -lt 120 ]; do '{}' 1; i=$((i + 1)); done\n",
                ready.display(),
                sleep.display()
            ),
        )
        .unwrap();
        // SAFETY: this recursive helper is the only test in its process.
        unsafe { std::env::set_var("PATH", &bin) };
        let lock = lock_path(scratch.path());
        std::fs::create_dir_all(&lock).unwrap();
        let owner = Owner {
            pid: std::process::id(),
            start: "legacy ps identity".to_string(),
            token: "retained".to_string(),
        };
        std::fs::write(owner_file(&lock), format_owner(&owner)).unwrap();
        let signals = crate::cleanup::Signals::install().unwrap();
        let ready_for_signal = ready.clone();
        let sender = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !ready_for_signal.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(ready_for_signal.exists());
            // SAFETY: the helper owns an installed SIGTERM handler.
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
        });
        let started = std::time::Instant::now();
        let result = acquire(scratch.path(), false, &test_log(), None, &mut Vec::new());
        let elapsed = started.elapsed();
        sender.join().unwrap();
        let status = signals.finish(if result.is_ok() { 0 } else { 1 });

        assert_eq!(status, 128 + libc::SIGTERM);
        assert_eq!(read_owner(&lock), Some(owner));
        // Teardown takes at most about 40s even with late walks (1s TERM
        // grace, about 1.5s hard phase, then up to three late walks, each
        // starting within the 5s budget, and the 10s dying grace plus at most
        // two such walks), so 60s leaves room for a loaded host while waiting
        // out the 120s fixture still fails.
        assert!(
            elapsed < std::time::Duration::from_secs(60),
            "acquire waited {elapsed:?} for the interrupted probe"
        );
    }

    #[test]
    fn owner_rejects_malformed() {
        for bad in [
            "",
            "pid\t0\nstart\tx\ntoken\ty\n",
            "pid\t01\nstart\tx\ntoken\ty\n",
            "pid\tabc\nstart\tx\ntoken\ty\n",
            "pid\t1\nstart\t\ntoken\ty\n",
            "pid\t1\nstart\tx\n",
            "start\tx\ntoken\ty\n",
            "pid\t1\nstart\tx\ntoken\ty\nextra",
        ] {
            assert_eq!(parse_owner(bad), None, "input: {bad:?}");
        }
        // Unknown keys are ignored (forward compatibility).
        assert_eq!(
            parse_owner("pid\t1\nstart\tx\ntoken\ty\nfuture\tz\n"),
            Some(Owner {
                pid: 1,
                start: "x".to_string(),
                token: "y".to_string(),
            })
        );
    }

    #[test]
    fn self_start_identity_is_stable() {
        let pid = std::process::id();
        let start = process_start(pid, None).expect("self identity");
        assert!(!start.is_empty());
        // Pinned re-probe agrees (PID-reuse protection round trip).
        assert_eq!(process_start(pid, Some(&start)), Some(start.clone()));
        // No such process: both backends agree on absence.
        assert_eq!(process_start(1 << 30, None), None);
        assert_eq!(process_start_proc(1 << 30), None);
        assert_eq!(process_start_ps(1 << 30), None);
    }

    #[test]
    fn tokens_are_unique() {
        let first = mint_token();
        let second = mint_token();
        assert_ne!(first, second);
        assert!(first.starts_with(&std::process::id().to_string()));
    }

    #[test]
    fn acquire_release_cycle() {
        let scratch = dot_test_support::TempDir::new("lock-cycle").expect("scratch");
        let log = test_log();
        let mut warnings = Vec::new();
        let guard = acquire(scratch.path(), false, &log, None, &mut warnings).expect("acquire");
        assert!(guard.is_current());
        assert!(warnings.is_empty(), "fresh acquire warned");
        // Re-entry under the same token succeeds without blocking.
        let token = guard.token().to_string();
        let dir = guard.lock_dir().to_path_buf();
        let again =
            acquire(scratch.path(), false, &log, Some(&token), &mut warnings).expect("reenter");
        assert_eq!(again.token(), token);
        // Explicit release removes the lock; dropping the other guard
        // for the same (now ownerless) lock must remove nothing and
        // must not fail.
        assert!(again.release(&log, &mut Vec::new()));
        assert!(!dir.exists());
        drop(guard);
        assert!(!dir.exists());
    }

    #[test]
    fn drop_releases_unreleased_guard() {
        let scratch = dot_test_support::TempDir::new("lock-drop").expect("scratch");
        let log = test_log();
        let dir = scratch.path().join(DOT_DIR_NAME).join(LOCK_DIR_NAME);
        {
            let _guard =
                acquire(scratch.path(), false, &log, None, &mut Vec::new()).expect("acquire");
        }
        assert!(!dir.exists());
    }

    #[test]
    fn initializing_empty_lock_reports_busy() {
        let scratch = dot_test_support::TempDir::new("lock-init").expect("scratch");
        let dir = scratch.path().join(DOT_DIR_NAME).join(LOCK_DIR_NAME);
        std::fs::create_dir_all(&dir).expect("empty lock");
        assert!(is_initializing(&dir));
        let log = test_log();
        let mut warnings = Vec::new();
        match acquire(scratch.path(), false, &log, None, &mut warnings) {
            Err(Error::LockBusy { message, .. }) => {
                assert!(message.contains("initializing"), "{message:?}");
            }
            other => panic!("expected busy, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn acquire_refuses_a_symlinked_state_parent_without_touching_target() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let scratch = dot_test_support::TempDir::new("lock-parent-link").expect("scratch");
        let target = scratch.path().join("unrelated-target");
        std::fs::create_dir(&target).expect("target directory");
        let sentinel = target.join("sentinel");
        std::fs::write(&sentinel, b"must survive").expect("target content");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
            .expect("target mode");
        symlink(&target, scratch.path().join(DOT_DIR_NAME)).expect("state symlink");

        let result = acquire(scratch.path(), false, &test_log(), None, &mut Vec::new());

        assert!(result.is_err(), "symlinked state parent must be refused");
        assert_eq!(
            std::fs::read(&sentinel).expect("target content"),
            b"must survive"
        );
        assert_eq!(
            std::fs::metadata(&target)
                .expect("target metadata")
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "refusal must not chmod the symlink target"
        );
    }

    fn record(pid: u32, token: &str) -> Owner {
        Owner {
            pid,
            start: "proc:1".to_string(),
            token: token.to_string(),
        }
    }

    /// A lock directory with this owner record.
    fn lock_of(root: &Path, owner: &Owner) -> PathBuf {
        let lock_dir = root.join("lock");
        std::fs::create_dir_all(&lock_dir).unwrap();
        std::fs::write(owner_file(&lock_dir), format_owner(owner)).unwrap();
        lock_dir
    }

    fn names(lock_dir: &Path) -> Vec<String> {
        std::fs::read_dir(lock_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    #[test]
    fn a_lock_taken_over_since_the_judgement_is_not_reclaimed() {
        let root = dot_test_support::TempDir::new("lock-taken-over").unwrap();
        let (dead, next) = (record(1 << 30, "dead"), record(std::process::id(), "next"));
        let lock_dir = lock_of(root.path(), &next);
        assert!(!reclaim_stale(&lock_dir, Some(&dead)));
        assert!(!reclaim_stale(&lock_dir, None));
        assert_eq!(read_owner(&lock_dir), Some(next));
    }

    #[test]
    fn a_record_claimed_by_mistake_goes_back() {
        // The takeover comes after the first look, right before the claim.
        let root = dot_test_support::TempDir::new("lock-claimed").unwrap();
        let (dead, next) = (record(1 << 30, "dead"), record(std::process::id(), "next"));
        let lock_dir = lock_of(root.path(), &next);
        assert_eq!(claim_judged(&owner_file(&lock_dir), Some(&dead)), None);
        assert_eq!(read_owner(&lock_dir), Some(next));
        assert_eq!(names(&lock_dir).len(), 1, "a claim was left behind");
    }

    #[test]
    fn a_new_lock_without_a_record_is_not_reclaimed() {
        let root = dot_test_support::TempDir::new("lock-new").unwrap();
        let lock_dir = root.path().join("lock");
        std::fs::create_dir(&lock_dir).unwrap();
        assert!(!reclaim_stale(&lock_dir, None));
        assert!(lock_dir.is_dir());
    }

    #[test]
    fn a_lock_that_cannot_be_reclaimed_is_reported_except_to_cron() {
        let state = dot_test_support::TempDir::new("lock-foreign").unwrap();
        std::fs::create_dir_all(state.path().join("dot")).unwrap();
        let lock_dir = lock_path(state.path());
        std::fs::create_dir(&lock_dir).unwrap();
        std::fs::write(lock_dir.join("foreign"), "").unwrap();
        age(&lock_dir);
        for (cron, said) in [
            (false, "  warning: dot update already running\n"),
            (true, ""),
        ] {
            let mut sink = Vec::new();
            assert!(matches!(
                acquire(state.path(), cron, &test_log(), None, &mut sink),
                Err(Error::LockBusy { .. })
            ));
            assert_eq!(String::from_utf8(sink).unwrap(), said, "cron {cron}");
        }
    }

    #[test]
    fn what_killed_reclaimers_left_does_not_block_the_lock() {
        let state = dot_test_support::TempDir::new("lock-leftovers").unwrap();
        std::fs::create_dir_all(state.path().join("dot")).unwrap();
        let lock_dir = lock_path(state.path());
        std::fs::create_dir(&lock_dir).unwrap();
        std::fs::write(lock_dir.join(format!("{CLAIM_PREFIX}1.2.3")), "old").unwrap();
        std::fs::create_dir(lock_dir.join(GUARD_DIR_NAME)).unwrap();
        age(&lock_dir);
        let guard = acquire(state.path(), false, &test_log(), None, &mut Vec::new()).unwrap();
        assert_eq!(names(&lock_dir), ["owner"]);
        assert!(guard.release(&test_log(), &mut Vec::new()));
        assert!(!lock_dir.exists());
    }

    #[test]
    fn a_damaged_record_is_reclaimed_once_it_is_old() {
        let root = dot_test_support::TempDir::new("lock-damaged").unwrap();
        let lock_dir = root.path().join("lock");
        std::fs::create_dir(&lock_dir).unwrap();
        std::fs::write(owner_file(&lock_dir), "pid").unwrap();
        // The directory can be old while a run writes its record.
        age(&lock_dir);
        assert!(!reclaim_stale(&lock_dir, None));
        assert!(owner_file(&lock_dir).exists());
        age(&owner_file(&lock_dir));
        assert!(reclaim_stale(&lock_dir, None));
        assert!(!lock_dir.exists());
    }

    #[test]
    fn a_run_that_stood_still_before_its_record_has_lost_the_lock() {
        let state = dot_test_support::TempDir::new("lock-stood-still").unwrap();
        let lock_dir = lock_path(state.path());
        std::fs::create_dir_all(&lock_dir).unwrap();
        let path = owner_file(&lock_dir);
        let (slow, file) = (record(1, "slow"), std::fs::File::create(&path).unwrap());
        age(&path);
        age(&lock_dir);
        let guard = acquire(state.path(), false, &test_log(), None, &mut Vec::new()).unwrap();
        fill_owner(file, &slow).unwrap();
        assert_ne!(read_owner(&lock_dir), Some(slow));
        assert!(guard.is_current());
    }

    /// Make a file or directory look long untouched.
    fn age(path: &Path) {
        std::fs::File::open(path)
            .and_then(|file| file.set_modified(std::time::UNIX_EPOCH))
            .unwrap();
        assert!(!is_initializing(path));
    }

    #[test]
    fn a_dead_owners_lock_goes_to_one_run_only() {
        contend(|lock_dir, round| {
            let dead = record(1 << 30, &format!("dead-{round}"));
            std::fs::write(owner_file(lock_dir), format_owner(&dead)).unwrap();
        });
    }

    #[test]
    fn an_old_lock_without_a_record_goes_to_one_run_only() {
        contend(|lock_dir, _| age(lock_dir));
    }

    #[test]
    fn a_release_succeeds_when_another_run_uses_the_directory() {
        // What can lie there when the directory is removed, and whether that
        // counts as released.
        for (name, expected) in [("owner.reclaim.1.2.3", true), ("foreign", false)] {
            let state = dot_test_support::TempDir::new("lock-moved-in").unwrap();
            let guard = acquire(state.path(), false, &test_log(), None, &mut Vec::new()).unwrap();
            let other = guard.lock_dir().join(name);
            std::fs::write(&other, b"").unwrap();
            let mut sink = Vec::new();
            assert_eq!(guard.release(&test_log(), &mut sink), expected, "{name}");
            assert_eq!(sink.is_empty(), expected, "{name}");
            assert!(other.exists());
            assert!(!other.with_file_name(OWNER_FILE_NAME).exists());
        }
    }

    /// Take the record of `lock_dir` away for a moment, as a run does that
    /// judged an older owner, while `run` works.
    fn while_looked_at<T>(lock_dir: &Path, run: impl FnOnce() -> T) -> T {
        let claim = claim_file(&owner_file(lock_dir)).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                std::fs::rename(&claim, owner_file(lock_dir)).unwrap();
            });
            run()
        })
    }

    #[test]
    fn a_record_that_another_run_looks_at_is_awaited() {
        let patience = Duration::from_secs(60);
        let state = dot_test_support::TempDir::new("lock-looked-at").unwrap();
        let guard = acquire(state.path(), false, &test_log(), None, &mut Vec::new()).unwrap();
        let lock_dir = guard.lock_dir().to_path_buf();
        // A run that has just written its record has the lock.
        let owner = while_looked_at(&lock_dir, || settled_owner(&lock_dir, patience));
        assert_eq!(owner.map(|owner| owner.token), Some(guard.token.clone()));
        // A run that ends lets go of it.
        assert!(while_looked_at(&lock_dir, || guard.give_up(patience)));
        assert!(!lock_dir.exists());
    }

    #[test]
    fn a_damaged_or_vanished_lock_is_not_awaited() {
        let patience = Duration::from_secs(60);
        let started = Instant::now();
        let root = dot_test_support::TempDir::new("lock-gone").unwrap();
        assert_eq!(settled_owner(&root.path().join("lock"), patience), None);
        std::fs::write(owner_file(root.path()), "pid").unwrap();
        assert_eq!(settled_owner(root.path(), patience), None);
        assert!(started.elapsed() < patience / 2);
    }

    #[test]
    fn a_release_leaves_the_lock_of_another_run_alone() {
        let state = dot_test_support::TempDir::new("lock-of-another").unwrap();
        let guard = acquire(state.path(), false, &test_log(), None, &mut Vec::new()).unwrap();
        let lock_dir = guard.lock_dir().to_path_buf();
        let other = record(1, "other");
        std::fs::write(owner_file(&lock_dir), format_owner(&other)).unwrap();
        let mut sink = Vec::new();
        assert!(!guard.release(&test_log(), &mut sink));
        assert!(String::from_utf8_lossy(&sink).contains("unable to remove"));
        assert_eq!(read_owner(&lock_dir), Some(other));
    }

    /// Several runs want a lock that `abandon` made look left behind.
    fn contend(abandon: impl Fn(&Path, u32)) {
        use std::sync::atomic::AtomicUsize;

        let root = dot_test_support::TempDir::new("lock-contenders").unwrap();
        let state = root.path();
        for round in 0..20 {
            std::fs::create_dir_all(state.join("dot")).unwrap();
            let lock_dir = lock_path(state);
            std::fs::create_dir(&lock_dir).unwrap();
            abandon(&lock_dir, round);
            let (holding, taken) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        start.wait();
                        let mut sink = Vec::new();
                        let Ok(guard) = acquire(state, true, &test_log(), None, &mut sink) else {
                            return;
                        };
                        taken.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(holding.fetch_add(1, Ordering::SeqCst), 0, "two holders");
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        assert!(guard.is_current(), "the lock was taken from its holder");
                        holding.fetch_sub(1, Ordering::SeqCst);
                        assert!(
                            guard.release(&test_log(), &mut sink),
                            "{}",
                            String::from_utf8_lossy(&sink)
                        );
                    });
                }
            });
            assert!(taken.load(Ordering::SeqCst) >= 1, "nobody got the lock");
        }
    }

    #[test]
    fn owner_activity_classifies_every_probe_outcome() {
        let owner = Owner {
            pid: 4242,
            start: "proc:99".to_string(),
            token: "4242.0.0".to_string(),
        };
        // A dead pid is stale whatever the probe observed.
        assert_eq!(
            classify_owner_activity(&owner, false, Err(ProbeFailure::Unknown)),
            OwnerActivity::Stale
        );
        assert_eq!(
            classify_owner_activity(&owner, true, Ok(Some("proc:99".to_string()))),
            OwnerActivity::Active
        );
        assert_eq!(
            classify_owner_activity(&owner, true, Ok(Some("proc:100".to_string()))),
            OwnerActivity::Stale
        );
        assert_eq!(
            classify_owner_activity(&owner, true, Ok(None)),
            OwnerActivity::Stale
        );
        // Probe failures are their own outcomes (never stale, never
        // active): `acquire` refuses on `Unknown`, and doctor renders
        // its own row for both.
        assert_eq!(
            classify_owner_activity(&owner, true, Err(ProbeFailure::Unknown)),
            OwnerActivity::Unknown
        );
        assert_eq!(
            classify_owner_activity(&owner, true, Err(ProbeFailure::Interrupted)),
            OwnerActivity::Interrupted
        );
    }
}
