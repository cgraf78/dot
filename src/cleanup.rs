//! Owned resources and POSIX process lifecycle.
//!
//! Registry owns explicitly registered temporary paths.
//! Callers invoke its idempotent cleanup; scoped owners provide Drop where
//! required. Native suite supervision additionally reserves each session
//! leader until descendant teardown completes, then reaps through Child.
//!
//! std owns spawn, file I/O and reaping. This module centralizes the small
//! libc boundary for signal handlers, session identity, non-reaping waitid,
//! descendant adoption, and TERM/group delivery, which std does not expose. Handler callbacks
//! only publish an atomic cancellation flag; resource cleanup runs normally.

use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::errors::{Error, Result};
use crate::stillness::Stillness;

#[path = "foreground_job.rs"]
mod foreground_job;

/// TERM grace: 20 attempts × 50ms, mirroring
/// `DOT_CLEANUP_GRACE_ATTEMPTS=20` and `sleep 0.05`.
pub const GRACE_ATTEMPTS: u32 = 20;
/// Milliseconds between grace polls.
pub const GRACE_INTERVAL_MS: u64 = 50;
/// Exit status used when owned subprocess cleanup could not be proven.
pub(crate) const CLEANUP_INCOMPLETE_STATUS: i32 = 125;

/// Status of a foreground command that was stopped at its deadline, as
/// `timeout` reports it.
pub(crate) const TIMED_OUT_STATUS: i32 = 124;
/// Maximum combined stdout/stderr retained from an inspection subprocess.
/// Repository and provider-preparation queries are data producers, not
/// unbounded streaming commands; exceeding this boundary fails the query and
/// tears down its owned session.
pub(crate) const COMMAND_CAPTURE_LIMIT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const COMMAND_CAPTURE_LIMIT_ERROR: &str = "subprocess output exceeded its safety limit";
/// Quick `git rev-parse` probes must never hang the caller: user Git
/// wrappers, wedged repositories, and lock contention can stall a probe
/// indefinitely, so revision reads carry a bounded deadline and report
/// missing on timeout instead of blocking startup or provider checks.
pub(crate) const REVISION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const COMMAND_CAPTURE_TICK_BYTES: usize = 64 * 1024;
const COMMAND_CAPTURE_FINAL_BYTES: usize = 1024 * 1024;
const SESSION_BOUNDARY_ENV: &str = "DOT_OWNED_SESSION_BOUNDARY_V1";
const SESSION_LEASE_FDS_ENV: &str = "DOT_OWNED_SESSION_LEASE_FDS_V1";
const SESSION_CONTROL_FDS_ENV: &str = "DOT_OWNED_SESSION_CONTROL_FDS_V1";
const SESSION_BOUNDARY_BYTES: usize = 32;
const MAX_ANCESTOR_BOUNDARIES: usize = 16;
const MAX_ACTIVE_NESTED_SESSIONS: usize = 1024;
const CONTROL_FRAME_MAGIC: &[u8; 4] = b"DTS2";
const CONTROL_FRAME_BYTES: usize = 4 + std::mem::size_of::<u32>() + SESSION_BOUNDARY_BYTES * 2;
static OUTWARD_WRITE_ABORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static TARGET_SIGCHLD_IGNORED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static TARGET_SIGCHLD_FLAGS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static ENTRY_STDIO_MASK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
const ENTRY_STDIO_INITIALIZED: u8 = 1 << 7;

extern "C" fn capture_entry_stdio() {
    let mut mask = ENTRY_STDIO_INITIALIZED;
    for descriptor in 0..=2 {
        if unsafe { libc::fcntl(descriptor, libc::F_GETFD) } >= 0 {
            mask |= 1 << descriptor;
        }
    }
    ENTRY_STDIO_MASK.store(mask, std::sync::atomic::Ordering::Relaxed);
}

// Rust's runtime deliberately reserves closed standard descriptors before
// `main`. ELF pre-initialization captures the kernel exec-boundary state before
// that normalization; Darwin does not synthesize the descriptors and its
// earliest image initializer provides the same stable snapshot.
// Plain `used` lets the macOS linker drop this initializer from test
// binaries (stable has no `used(linker)`); the functions below that
// consume the mask also take its address so the object is retained.
#[used]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
#[cfg_attr(
    any(target_os = "linux", target_os = "android"),
    unsafe(link_section = ".preinit_array")
)]
static CAPTURE_ENTRY_STDIO: extern "C" fn() = capture_entry_stdio;

// musl's static startup never executes `.preinit_array`, so without a
// second capture a musl binary arrives with a zero mask and the live
// probe below observes descriptors after Rust's pre-`main` stdio
// sanitization reopened closed ones on `/dev/null`. `.init_array`
// runs before `main` on musl too, so capture there as well; on glibc
// the preinit entry already ran first and this is a no-op. Priority
// `00000` sorts the entry ahead of every plain `.init_array`
// constructor, so no current or future initializer can reuse a closed
// descriptor before the capture observes it.
#[used]
#[cfg(any(target_os = "linux", target_os = "android"))]
#[cfg_attr(
    any(target_os = "linux", target_os = "android"),
    unsafe(link_section = ".init_array.00000")
)]
static CAPTURE_ENTRY_STDIO_LATE: extern "C" fn() = capture_entry_stdio_unless_captured;

#[cfg(any(target_os = "linux", target_os = "android"))]
extern "C" fn capture_entry_stdio_unless_captured() {
    if ENTRY_STDIO_MASK.load(std::sync::atomic::Ordering::Relaxed) & ENTRY_STDIO_INITIALIZED == 0 {
        capture_entry_stdio();
    }
}

/// Resolve the exec-boundary descriptor bitmap, probing live descriptors
/// when no static capture ran. Native Linux, Android, and macOS binaries
/// capture before `main` (`.preinit_array`, plus an `.init_array.00000`
/// fallback for libc startups like musl's that never execute preinit),
/// so the probe remains only for hosts with no initializer: Windows,
/// which has none, and embedding links whose garbage collection drops
/// the init sections. The probe then observes the descriptors the host
/// shares, which is the closest available answer outside a binary.
fn resolve_entry_stdio_mask(stored: u8) -> u8 {
    if stored & ENTRY_STDIO_INITIALIZED != 0 {
        return stored;
    }
    let mut mask = ENTRY_STDIO_INITIALIZED;
    for descriptor in 0..=2 {
        // SAFETY: fcntl with F_GETFD only observes descriptor validity.
        if unsafe { libc::fcntl(descriptor, libc::F_GETFD) } >= 0 {
            mask |= 1 << descriptor;
        }
    }
    mask
}

/// Whether a standard descriptor was open at exec. The binary entry point
/// uses this for informational commands that bypass the output relay, so a
/// descriptor closed at exec fails identically on both paths.
pub fn entry_stdio_open(descriptor: i32) -> bool {
    // Take the initializers' addresses so the linker keeps their objects
    // (see above).
    std::hint::black_box(&CAPTURE_ENTRY_STDIO);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    std::hint::black_box(&CAPTURE_ENTRY_STDIO_LATE);
    let mask = ENTRY_STDIO_MASK.load(std::sync::atomic::Ordering::Relaxed);
    if mask & ENTRY_STDIO_INITIALIZED == 0 {
        // No exec-boundary capture ran (Windows has no initializer;
        // embedding links may drop the init sections): probe live.
        return descriptor >= 0 && unsafe { libc::fcntl(descriptor, libc::F_GETFD) } >= 0;
    }
    (0..=2).contains(&descriptor) && mask & (1 << descriptor) != 0
}

/// Keeps programs from being started while a descriptor is not marked
/// close-on-exec yet.
///
/// A program inherits every descriptor that is open and unmarked when it is
/// forked. macOS cannot create a socket pair, a pipe or a terminal pair marked:
/// that takes a second call, and another thread can fork in between. Its program
/// then has the descriptor for life. If that is the lease of a session, Dot
/// waits for the program although it has nothing to do with the session, and
/// reports a command that has ended as one that left something running.
///
/// Whoever creates such descriptors or forks takes the pass first. Forks exclude
/// each other too, since the standard library makes a pipe of its own for each.
pub(crate) struct ForkGate {
    taken: Mutex<bool>,
    freed: std::sync::Condvar,
}

/// The right to create descriptors or to fork, given back when it is dropped.
/// Unlike a mutex guard, another thread may do that.
pub(crate) struct ForkPass(&'static ForkGate);

static FORK_GATE: ForkGate = ForkGate::new();

impl ForkGate {
    const fn new() -> Self {
        Self {
            taken: Mutex::new(false),
            freed: std::sync::Condvar::new(),
        }
    }

    fn enter(&'static self) -> ForkPass {
        let taken = self.taken.lock().unwrap_or_else(|error| error.into_inner());
        let mut taken = self
            .freed
            .wait_while(taken, |taken| *taken)
            .unwrap_or_else(|error| error.into_inner());
        *taken = true;
        ForkPass(self)
    }

    /// [`Self::enter`] for a caller with a deadline: `None` once it is over.
    fn enter_until(&'static self, deadline: Instant) -> Option<ForkPass> {
        let left = deadline.saturating_duration_since(Instant::now());
        let taken = self.taken.lock().unwrap_or_else(|error| error.into_inner());
        let (mut taken, _) = self
            .freed
            .wait_timeout_while(taken, left, |taken| *taken)
            .unwrap_or_else(|error| error.into_inner());
        if *taken {
            return None;
        }
        *taken = true;
        Some(ForkPass(self))
    }
}

impl Drop for ForkPass {
    fn drop(&mut self) {
        let mut taken = self
            .0
            .taken
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *taken = false;
        self.0.freed.notify_one();
    }
}

/// Whether this kernel can only mark a descriptor after it has created it.
const MARKS_LATE: bool = !cfg!(any(target_os = "linux", target_os = "android"));

/// The pass of [`FORK_GATE`], or nothing where no one needs it. Hold it only
/// from the creation of a descriptor to its mark, or for a fork.
pub(crate) fn fork_pass() -> Option<ForkPass> {
    MARKS_LATE.then(|| FORK_GATE.enter())
}

/// The pass of a launch, which covers the fork and not all of `spawn`: that
/// returns only when the program runs, and one that starts slowly must not hold
/// up the others. The thread that hears from the child gives the pass back, and
/// it does so before anything else. If the child never came to be, the
/// launching thread does.
///
/// The child enters its working directory before it reports, so one on a network
/// volume that does not answer holds up every launch, not only its own.
#[derive(Clone, Default)]
struct LaunchPass(std::sync::Arc<Mutex<Option<ForkPass>>>);

impl LaunchPass {
    fn take(&self) {
        let pass = fork_pass();
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = pass;
    }

    fn give_back(&self) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
    }
}

/// Create an internal socket pair that cannot alias stdin, stdout, or stderr.
///
/// `socketpair(2)` returns the lowest available descriptors. A caller that
/// intentionally closed stdio can therefore receive fd 0, 1, or 2; passing
/// such an endpoint through `Command` would silently change target stdio.
/// Normalize each owned endpoint with close-on-exec and let RAII close every
/// partial result on failure.
pub(crate) fn internal_stream_pair() -> std::io::Result<(
    std::os::unix::net::UnixStream,
    std::os::unix::net::UnixStream,
)> {
    let pass = fork_pass();
    let (left, right) = std::os::unix::net::UnixStream::pair()?;
    drop(pass);
    use std::os::fd::{FromRawFd as _, IntoRawFd as _};
    let left = normalize_internal_fd(left.into_raw_fd())?;
    let right = normalize_internal_fd(right.into_raw_fd())?;
    // SAFETY: each descriptor is uniquely owned and has been normalized.
    let left = unsafe { std::os::unix::net::UnixStream::from_raw_fd(left.into_raw_fd()) };
    // SAFETY: each descriptor is uniquely owned and has been normalized.
    let right = unsafe { std::os::unix::net::UnixStream::from_raw_fd(right.into_raw_fd()) };
    Ok((left, right))
}

fn internal_datagram_pair() -> std::io::Result<(
    std::os::unix::net::UnixDatagram,
    std::os::unix::net::UnixDatagram,
)> {
    use std::os::fd::{FromRawFd as _, IntoRawFd as _};
    let pass = fork_pass();
    let (left, right) = std::os::unix::net::UnixDatagram::pair()?;
    drop(pass);
    // Keep default buffer sizes: a large buffer queues bulk stdout flood
    // ahead of stderr diagnostics and the finish record, starving them
    // behind a blocked sink (head-of-line blocking). Small buffers keep
    // backpressure at the writer, where the retry quantum below paces it.
    let left = normalize_internal_fd(left.into_raw_fd())?;
    let right = normalize_internal_fd(right.into_raw_fd())?;
    // SAFETY: each descriptor is uniquely owned and has been normalized.
    let left = unsafe { std::os::unix::net::UnixDatagram::from_raw_fd(left.into_raw_fd()) };
    // SAFETY: each descriptor is uniquely owned and has been normalized.
    let right = unsafe { std::os::unix::net::UnixDatagram::from_raw_fd(right.into_raw_fd()) };
    Ok((left, right))
}

fn normalize_internal_fd(fd: i32) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    // SAFETY: ownership is transferred exactly once into OwnedFd; every error
    // path drops the currently owned descriptor.
    let descriptor = unsafe { OwnedFd::from_raw_fd(fd) };
    if descriptor.as_raw_fd() >= 3 {
        let flags = unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_GETFD) };
        if flags < 0
            || unsafe {
                libc::fcntl(
                    descriptor.as_raw_fd(),
                    libc::F_SETFD,
                    flags | libc::FD_CLOEXEC,
                )
            } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        return Ok(descriptor);
    }
    let duplicate = unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if duplicate < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: F_DUPFD_CLOEXEC returned a new owned descriptor.
    let duplicate = unsafe { OwnedFd::from_raw_fd(duplicate) };
    Ok(duplicate)
}

#[derive(Clone)]
struct ActiveSessionBoundary {
    boundary: String,
    control: std::sync::Arc<std::sync::Mutex<NestedControlState>>,
}

struct NestedControlState {
    complete: bool,
    supervisors: std::collections::BTreeMap<String, u32>,
}

impl NestedControlState {
    fn new() -> Self {
        Self {
            complete: true,
            supervisors: std::collections::BTreeMap::new(),
        }
    }
}

fn active_session_boundaries() -> &'static Mutex<
    std::collections::BTreeMap<u32, std::collections::BTreeMap<u64, ActiveSessionBoundary>>,
> {
    static BOUNDARIES: OnceLock<
        Mutex<
            std::collections::BTreeMap<u32, std::collections::BTreeMap<u64, ActiveSessionBoundary>>,
        >,
    > = OnceLock::new();
    BOUNDARIES.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()))
}

static NEXT_PROCESS_REGISTRATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

fn next_process_registration() -> u64 {
    NEXT_PROCESS_REGISTRATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

fn register_session_boundary(
    pid: u32,
    token: &str,
    control: std::sync::Arc<std::sync::Mutex<NestedControlState>>,
) -> u64 {
    let _state = PROCESS_OWNERSHIP_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let registration = next_process_registration();
    active_session_boundaries()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(pid)
        .or_default()
        .insert(
            registration,
            ActiveSessionBoundary {
                boundary: token.to_string(),
                control,
            },
        );
    PROCESS_OWNERSHIP_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    registration
}

fn unregister_session_boundary(pid: u32, registration: u64) {
    let _state = PROCESS_OWNERSHIP_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut boundaries = active_session_boundaries()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let removed = boundaries
        .get_mut(&pid)
        .is_some_and(|registrations| registrations.remove(&registration).is_some());
    if boundaries
        .get(&pid)
        .is_some_and(std::collections::BTreeMap::is_empty)
    {
        boundaries.remove(&pid);
    }
    if removed {
        PROCESS_OWNERSHIP_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn session_boundary(pid: u32) -> Option<String> {
    active_session_boundaries()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&pid)
        .and_then(|registrations| registrations.last_key_value())
        .map(|(_registration, active)| active.boundary.clone())
}

fn session_control(pid: u32) -> Option<std::sync::Arc<std::sync::Mutex<NestedControlState>>> {
    active_session_boundaries()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&pid)
        .and_then(|registrations| registrations.last_key_value())
        .map(|(_registration, active)| active.control.clone())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn is_registered_session_leader(pid: u32) -> bool {
    active_session_boundaries()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains_key(&pid)
}

/// Live wait-status owners by PID, each holding the owner's start-tick
/// identity so a recycled PID never inherits the retained-status skip.
type StatusChildRegistrations =
    std::collections::BTreeMap<u32, std::collections::BTreeMap<u64, Option<ProcessIdentity>>>;

fn active_status_children() -> &'static Mutex<StatusChildRegistrations> {
    static CHILDREN: OnceLock<Mutex<StatusChildRegistrations>> = OnceLock::new();
    CHILDREN.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()))
}

/// Snapshot the wait-status owner's identity at registration time, so a
/// later process that recycled the PID is never mistaken for the retained
/// child. Registration always targets a live (possibly zombie) process, so
/// procfs exposes its start tick; a vanished PID records `None` and keeps
/// the legacy conservative skip.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn snapshot_registration_identity(pid: u32) -> Option<ProcessIdentity> {
    linux_process_info(pid).map(|process| process.identity)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn snapshot_registration_identity(_pid: u32) -> Option<ProcessIdentity> {
    None
}

static STATUS_CHILD_LAUNCHES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static PROCESS_OWNERSHIP_STATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
static PROCESS_OWNERSHIP_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

struct StatusChildLaunch {
    track_generation: bool,
}

impl StatusChildLaunch {
    fn begin() -> Self {
        Self::begin_with_generation(true)
    }

    fn begin_with_generation(track_generation: bool) -> Self {
        let _state = PROCESS_OWNERSHIP_STATE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        STATUS_CHILD_LAUNCHES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if track_generation {
            PROCESS_OWNERSHIP_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Self { track_generation }
    }
}

impl Drop for StatusChildLaunch {
    fn drop(&mut self) {
        let _state = PROCESS_OWNERSHIP_STATE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        STATUS_CHILD_LAUNCHES.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        if self.track_generation {
            PROCESS_OWNERSHIP_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[derive(Debug)]
struct StatusChildRegistration {
    pid: u32,
    registration: u64,
    track_generation: bool,
}

impl StatusChildRegistration {
    fn new(pid: u32) -> Self {
        Self::new_with_generation(pid, true)
    }

    fn new_with_generation(pid: u32, track_generation: bool) -> Self {
        let _state = PROCESS_OWNERSHIP_STATE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let registration = next_process_registration();
        let identity = snapshot_registration_identity(pid);
        active_status_children()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(pid)
            .or_default()
            .insert(registration, identity);
        if track_generation {
            PROCESS_OWNERSHIP_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Self {
            pid,
            registration,
            track_generation,
        }
    }
}

impl Drop for StatusChildRegistration {
    fn drop(&mut self) {
        let _state = PROCESS_OWNERSHIP_STATE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut children = active_status_children()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let removed = children
            .get_mut(&self.pid)
            .is_some_and(|registrations| registrations.remove(&self.registration).is_some());
        if children
            .get(&self.pid)
            .is_some_and(|entries| entries.is_empty())
        {
            children.remove(&self.pid);
        }
        if removed && self.track_generation {
            PROCESS_OWNERSHIP_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

// Needed on macOS test builds (registry bookkeeping assertions) in addition
// to the Linux/Android reconciliation passes that use it in production.
#[cfg(any(test, target_os = "linux", target_os = "android"))]
fn is_registered_status_child(pid: u32) -> bool {
    active_status_children()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains_key(&pid)
}

/// Whether this snapshot row is the retained wait-status owner rather than
/// a later process that recycled its PID. Registrations outlive the child's
/// death (the owner holds them through teardown), so a bare PID match would
/// skip a live session member that reused the number. The skip applies only
/// when a registration's start tick matches this row; unknown identity on
/// either side (portable snapshots, a PID that vanished before registration
/// could snapshot it) keeps the legacy conservative skip.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn is_retained_status_child(process: &ProcessInfo) -> bool {
    let children = active_status_children()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some(registrations) = children.get(&process.pid) else {
        return false;
    };
    let Some(current) = process.identity.start else {
        return !registrations.is_empty();
    };
    registrations.values().any(|stored| match stored {
        None => true,
        Some(known) => known.start == Some(current),
    })
}

/// Live owned-session lease writers by session leader. A direct child that
/// holds this session's lease socket inherited it through this session's
/// spawn tree, which is the only positive parentage proof available once a
/// reparented orphan has scrubbed its environment marker. Foreign children
/// of an embedded host process never hold it.
fn active_session_leases() -> &'static Mutex<std::collections::BTreeMap<u32, u64>> {
    static LEASES: OnceLock<Mutex<std::collections::BTreeMap<u32, u64>>> = OnceLock::new();
    LEASES.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()))
}

fn register_session_lease(leader: u32, inode: u64) {
    let _state = PROCESS_OWNERSHIP_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    active_session_leases()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(leader, inode);
    PROCESS_OWNERSHIP_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

fn unregister_session_lease(leader: u32) {
    let _state = PROCESS_OWNERSHIP_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let removed = active_session_leases()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&leader)
        .is_some();
    if removed {
        PROCESS_OWNERSHIP_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Identities a session actually observed as its members. The
/// adopted-zombie reaper may only consume wait status for these: an
/// unregistered direct zombie outside this set is either foreign (an
/// embedded host's child) or retained through a live handle, and stealing
/// its status would hand its owner a spurious `ECHILD`. Entries carry the
/// kernel start generation, so PID reuse can never match a stale record.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn known_session_descendants() -> &'static Mutex<std::collections::BTreeSet<ProcessIdentity>> {
    static KNOWN: OnceLock<Mutex<std::collections::BTreeSet<ProcessIdentity>>> = OnceLock::new();
    KNOWN.get_or_init(|| Mutex::new(std::collections::BTreeSet::new()))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn record_session_descendant(identity: &ProcessIdentity) {
    known_session_descendants()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(identity.clone());
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn is_recorded_session_descendant(identity: &ProcessIdentity) -> bool {
    known_session_descendants()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains(identity)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn forget_session_descendant(identity: &ProcessIdentity) {
    known_session_descendants()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(identity);
}

/// Reap recorded adoptees that `waitid(P_ALL)` cannot reach behind a
/// protected waitable child, without a host-wide snapshot. Every member the
/// session observed is already recorded with its kernel start generation,
/// so targeted `P_PID` waits prove the same attribution enumeration would.
/// A snapshot here would serialize every teardown on `/proc` and miss its
/// deadline under parallel load, failing sessions that are otherwise
/// clean. Unrecorded same-group stragglers are swept next by
/// [`reap_session_group_stragglers`]; only members that also left their
/// leader's group wait for a pass whose `P_ALL` drain is unblocked.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn reap_recorded_descendants() -> std::io::Result<()> {
    let recorded = known_session_descendants()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    if recorded.is_empty() {
        return Ok(());
    }
    let _fork_registration = STATUS_CHILD_FORK_REGISTRATION
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for identity in recorded {
        let Some(current) = linux_process_info(identity.pid) else {
            continue;
        };
        if current.identity != identity
            || current.live
            || current.parent != std::process::id()
            || is_registered_session_leader(current.pid)
            || is_registered_status_child(current.pid)
            || !reaper_may_consume(&current)
        {
            continue;
        }
        reap_observed_zombie(&current)?;
    }
    Ok(())
}

/// Whether the adopted-zombie reaper may consume this zombie's status. A
/// recorded adoptee was attributed while live; a zombie whose session is a
/// live registered leader is a session member the fast path never needed to
/// observe. With no registered owners at all, this process is exclusively
/// owned (a helper or a real binary between sessions), so an unregistered
/// direct zombie has no other plausible owner: the only exception is a child
/// whose pre-exec hook just failed, which the spawner still reports as an
/// error either way. Anything else is foreign or retained and keeps its
/// status. All three checks read live state, so overlapping launches can
/// delay discovery but never authorize consuming foreign status.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn reaper_may_consume(process: &ProcessInfo) -> bool {
    is_recorded_session_descendant(&process.identity)
        || is_registered_session_leader(process.session)
        || no_registered_owners()
}

/// Whether no session or status child currently owns wait status.
/// Production reaper passes always run under a live session registration;
/// only an exclusively owned process observes a fully idle registry.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn no_registered_owners() -> bool {
    active_session_boundaries()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_empty()
        && active_status_children()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn session_lease_inode(leader: u32) -> Option<u64> {
    active_session_leases()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&leader)
        .copied()
}

fn new_session_boundary() -> std::io::Result<String> {
    let mut random = [0u8; SESSION_BOUNDARY_BYTES];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let mut token = String::with_capacity(SESSION_BOUNDARY_BYTES * 2);
    use std::fmt::Write as _;
    for byte in random {
        write!(&mut token, "{byte:02x}").expect("write to String");
    }
    Ok(token)
}

fn command_environment(command: &Command, name: &str) -> Option<std::ffi::OsString> {
    if let Some((_key, value)) = command.get_envs().find(|(key, _value)| *key == name) {
        return value.map(std::ffi::OsStr::to_os_string);
    }
    std::env::var_os(name)
}

fn valid_boundary_token(token: &str) -> bool {
    token.len() == SESSION_BOUNDARY_BYTES * 2 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn session_boundary_chain(command: &Command, current: &str) -> std::io::Result<Vec<String>> {
    if !valid_boundary_token(current) {
        return Err(std::io::Error::other("invalid owned-session boundary"));
    }
    let mut tokens = match command_environment(command, SESSION_BOUNDARY_ENV) {
        None => Vec::new(),
        Some(value) => {
            let value = value
                .into_string()
                .map_err(|_| std::io::Error::other("invalid inherited owned-session boundary"))?;
            let tokens = value.split(':').map(str::to_owned).collect::<Vec<_>>();
            if tokens.is_empty()
                || tokens.len() >= MAX_ANCESTOR_BOUNDARIES
                || tokens.iter().any(|token| !valid_boundary_token(token))
            {
                return Err(std::io::Error::other(
                    "invalid or overlong inherited owned-session boundary",
                ));
            }
            tokens
        }
    };
    tokens.push(current.to_owned());
    Ok(tokens)
}

fn inherited_session_lease_fds(command: &Command) -> std::io::Result<Vec<i32>> {
    inherited_socket_fds(
        command_environment(command, SESSION_LEASE_FDS_ENV),
        "session lease",
    )
}

fn inherited_session_control_fds(command: &Command) -> std::io::Result<Vec<i32>> {
    inherited_socket_fds(
        command_environment(command, SESSION_CONTROL_FDS_ENV),
        "supervisor control",
    )
}

fn inherited_socket_fds(
    value: Option<std::ffi::OsString>,
    description: &str,
) -> std::io::Result<Vec<i32>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let value = value
        .to_str()
        .ok_or_else(|| std::io::Error::other(format!("invalid inherited {description} list")))?;
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut fds = Vec::new();
    for field in value.split(':') {
        if fds.len() >= MAX_ANCESTOR_BOUNDARIES {
            return Err(std::io::Error::other(format!(
                "too many inherited {description} descriptors"
            )));
        }
        let fd = field
            .parse::<i32>()
            .ok()
            .filter(|fd| *fd >= 3)
            .ok_or_else(|| {
                std::io::Error::other(format!("invalid inherited {description} descriptor"))
            })?;
        // SAFETY: fstat only writes initialized local storage and does not
        // consume the caller-owned descriptor.
        let mut metadata: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut metadata) } != 0
            || metadata.st_mode & libc::S_IFMT != libc::S_IFSOCK
            || fds.contains(&fd)
        {
            return Err(std::io::Error::other(format!(
                "invalid inherited {description} descriptor"
            )));
        }
        fds.push(fd);
    }
    Ok(fds)
}

fn send_nested_registration(
    control_fd: i32,
    boundary: &str,
    registration_fd: i32,
) -> std::io::Result<()> {
    send_nested_registration_with_pid(control_fd, boundary, registration_fd, std::process::id())
}

/// Bounded registration-send retries under control-queue pressure.
const NESTED_SEND_EAGAIN_RETRIES: u32 = 100;

fn send_nested_registration_with_pid(
    control_fd: i32,
    boundary: &str,
    registration_fd: i32,
    pid: u32,
) -> std::io::Result<()> {
    let mut frame = [0u8; CONTROL_FRAME_BYTES];
    frame[..4].copy_from_slice(CONTROL_FRAME_MAGIC);
    frame[4..8].copy_from_slice(&pid.to_be_bytes());
    frame[8..].copy_from_slice(boundary.as_bytes());
    let mut iovec = libc::iovec {
        iov_base: frame.as_mut_ptr().cast(),
        iov_len: frame.len(),
    };
    let control_bytes =
        unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as _) } as usize;
    let mut control = vec![0usize; control_bytes.div_ceil(std::mem::size_of::<usize>())];
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iovec;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // msg_controllen is size_t on Linux but socklen_t (u32) on macOS.
    message.msg_controllen = control_bytes as _;
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        if header.is_null() {
            return Err(std::io::Error::other(
                "could not construct nested-supervisor registration",
            ));
        }
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        // cmsg_len is size_t on Linux but socklen_t (u32) on macOS.
        (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as _) as _;
        std::ptr::write(
            libc::CMSG_DATA(header).cast::<libc::c_int>(),
            registration_fd,
        );
    }
    // One datagram carries one fixed frame and one private per-session stream.
    // The immediate parent validates the stream peer before acknowledging it.
    // A busy parent (mid-snapshot, mid-phase) momentarily backpressures its
    // datagram queue; a failed nonblocking send transmits nothing, so
    // retrying the same frame is safe. Bounded like the other pressure
    // retries so a wedged parent still fails instead of stalling spawn.
    let mut send_retries = 0;
    loop {
        let written = unsafe {
            libc::sendmsg(
                control_fd,
                &message,
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if written == frame.len() as isize {
            return Ok(());
        } else if written < 0 {
            let error = std::io::Error::last_os_error();
            if nested_send_retryable(&error) && send_retries < NESTED_SEND_EAGAIN_RETRIES {
                send_retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
                continue;
            }
            return Err(error);
        } else {
            return Err(std::io::Error::other("short supervisor registration"));
        }
    }
}

/// Transient control-queue pressure worth one more registration send.
/// `EAGAIN` means the parent's datagram buffer was momentarily full;
/// `EINTR` is a signal blip. Anything else fails immediately.
fn nested_send_retryable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
    )
}

fn publish_nested_supervisor(
    control_fds: &[i32],
    boundary: &str,
) -> std::io::Result<Option<std::os::unix::net::UnixStream>> {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;

    let Some(&control_fd) = control_fds.last() else {
        return Ok(None);
    };
    if control_fds.len() != 1 {
        return Err(std::io::Error::other(
            "nested supervision requires one immediate-parent control",
        ));
    }
    // This is the immediate supervisor's rendezvous, never a capability for
    // arbitrary target code.  The current wrapper uses it once, while its own
    // freshly created control endpoint is the only one passed across exec.
    let flags = unsafe { libc::fcntl(control_fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(control_fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let (mut local, parent) = internal_stream_pair()?;
    local.set_nonblocking(true)?;
    send_nested_registration(control_fd, boundary, parent.as_raw_fd())?;
    // Hold our copy of the registered end until the ACK below, not just
    // until the send. The datagram (with its in-flight descriptor) can
    // sit unread while the worker ticks, and closing our copy during
    // that window corrupts the pending macOS install: the worker has
    // received the same fd number twice (two map entries, one socket)
    // and links with phantom queued bytes plus HUP despite open peers.
    // Keeping the sender copy open until acknowledged removes the
    // close-during-queue race; the binding drops at scope end on every
    // return path.
    let _hold_parent_until_ack = parent;
    let deadline = cleanup_deadline();
    let mut reply = [0u8; 1];
    loop {
        match local.read(&mut reply) {
            Ok(1) if reply[0] == 1 => return Ok(Some(local)),
            Ok(0) | Ok(_) => {
                return Err(std::io::Error::other(
                    "nested-supervisor registration was rejected",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
        if received_signal().is_some() {
            return Err(signal_io_error());
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "nested-supervisor registration timed out",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct NestedRegistration {
    pid: u32,
    boundary: String,
    link: std::os::unix::net::UnixStream,
}

fn nested_peer_pid(fd: i32) -> std::io::Result<u32> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        let mut credentials: libc::ucred = std::mem::zeroed();
        let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        ) != 0
            || length as usize != std::mem::size_of::<libc::ucred>()
            || credentials.pid <= 0
        {
            return Err(std::io::Error::last_os_error());
        }
        u32::try_from(credentials.pid)
            .map_err(|_| std::io::Error::other("invalid nested-supervisor peer PID"))
    }

    #[cfg(target_os = "macos")]
    unsafe {
        let mut pid: libc::pid_t = 0;
        let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut length,
        ) != 0
            || length as usize != std::mem::size_of::<libc::pid_t>()
            || pid <= 0
        {
            return Err(std::io::Error::last_os_error());
        }
        u32::try_from(pid).map_err(|_| std::io::Error::other("invalid nested-supervisor peer PID"))
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    {
        let _ = fd;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "nested-supervisor peer identity is unavailable",
        ))
    }
}

fn receive_nested_registration(
    control: &std::os::unix::net::UnixDatagram,
) -> std::io::Result<Option<NestedRegistration>> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    let mut frame = [0u8; CONTROL_FRAME_BYTES + 1];
    let mut iovec = libc::iovec {
        iov_base: frame.as_mut_ptr().cast(),
        iov_len: frame.len(),
    };
    let control_bytes =
        unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as _) } as usize;
    // Every session's control worker polls this each millisecond, so keep the
    // ancillary buffer on the stack: a heap buffer per poll put parallel
    // sessions behind the static allocator's global lock. `usize` elements
    // give cmsghdr alignment; one descriptor needs far less than this.
    let mut ancillary = [0usize; 8];
    if control_bytes > std::mem::size_of_val(&ancillary) {
        return Err(std::io::Error::other(
            "nested control ancillary space exceeds its fixed buffer",
        ));
    }
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iovec;
    message.msg_iovlen = 1;
    message.msg_control = ancillary.as_mut_ptr().cast();
    // msg_controllen is size_t on Linux but socklen_t (u32) on macOS.
    message.msg_controllen = control_bytes as _;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    // The control socket is already nonblocking, so per-call flags are
    // redundant here. macOS CI invalidates the nested-supervisor channel on
    // every session while Linux never does; pass no flags so a platform
    // quirk in flag handling cannot fail the receive.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = 0;
    let received = unsafe { libc::recvmsg(control.as_raw_fd(), &mut message, flags) };
    if received < 0 {
        let error = std::io::Error::last_os_error();
        // macOS reports ECONNRESET (not EAGAIN) when the datagram queue is
        // empty: the child closes the CLOEXEC control writer at exec, so a
        // session with no nested supervisor deterministically resets while
        // Linux reports EAGAIN for the same state. Tolerate the reset as
        // "no data this tick": queued frames are still returned normally,
        // the worker keeps polling, and a reset carries no bytes that
        // could forge a delegation, so fail-closed behavior is unchanged.
        // Darwin reports a momentarily exhausted socket buffer as ENOBUFS
        // (raw 55, surfaced as `Uncategorized`), not `WouldBlock`; treat
        // it as transient like the other retryable reads.
        return if matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::ConnectionReset
        ) || error.raw_os_error() == Some(libc::ENOBUFS)
        {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let mut descriptors = Vec::new();
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let header_bytes = libc::CMSG_LEN(0) as usize;
                // cmsg_len is size_t on Linux but socklen_t (u32) on macOS.
                let payload_bytes = ((*header).cmsg_len as usize).saturating_sub(header_bytes);
                let count = payload_bytes / std::mem::size_of::<libc::c_int>();
                let values = libc::CMSG_DATA(header).cast::<libc::c_int>();
                for index in 0..count {
                    descriptors.push(*values.add(index));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    let invalid = received as usize != CONTROL_FRAME_BYTES
        || &frame[..4] != CONTROL_FRAME_MAGIC
        || message.msg_flags & libc::MSG_CTRUNC != 0
        || descriptors.len() != 1;
    if invalid {
        for descriptor in descriptors {
            unsafe { libc::close(descriptor) };
        }
        return Err(std::io::Error::other(
            "invalid nested-supervisor registration",
        ));
    }
    let descriptor = normalize_internal_fd(descriptors.pop().expect("one received descriptor"))?;
    // SAFETY: the normalized descriptor is one uniquely owned stream endpoint.
    let link = unsafe {
        std::os::unix::net::UnixStream::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(descriptor))
    };
    link.set_nonblocking(true)?;
    let pid = u32::from_be_bytes(frame[4..8].try_into().expect("registration PID"));
    let boundary = std::str::from_utf8(&frame[8..CONTROL_FRAME_BYTES])
        .ok()
        .filter(|token| valid_boundary_token(token))
        .ok_or_else(|| std::io::Error::other("invalid nested-supervisor boundary"))?
        .to_owned();
    if nested_peer_pid(link.as_raw_fd())? != pid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "nested-supervisor peer identity did not match",
        ));
    }
    Ok(Some(NestedRegistration {
        pid,
        boundary,
        link,
    }))
}

fn cleanup_deadline() -> Instant {
    Instant::now() + Duration::from_millis(GRACE_ATTEMPTS as u64 * GRACE_INTERVAL_MS)
}

/// Budget for one post-completion verification snapshot. Completion
/// verification is not latency-sensitive (the leader already exited and
/// reported), but a full process-table walk costs hundreds of
/// milliseconds under load — observed to 800ms for ~2150 rows on a
/// loaded host, plus the `ps` fallback. The 1s teardown grace starves
/// it and fails teardown (loaded-host DOT_TEARDOWN_FAIL); 5s covers
/// loaded hosts and slow CI with headroom while staying bounded. This
/// budget covers verification snapshots, and the search for what a
/// timed-out child has started (see `end_descendants`). Interruption paths keep
/// the 1s grace and their shared KILL window so Ctrl-C stays responsive,
/// with one exception: once KILL has reached every known member, a proof
/// still pending at the end of that window may run up to
/// `KILL_VERIFY_LATE_ATTEMPTS` more walks, each allowed to start within this
/// budget (see `kill_verification_deadline`), and a member the kernel is
/// still finishing after its KILL may extend the phase by up to
/// `KILL_DYING_GRACE` plus at most two walks (see `dying_grace_deadline`). On a loaded host that
/// can add several seconds to Ctrl-C, timeout and hook/provider
/// cancellation in exchange for not reporting a dead or dying session as
/// incomplete.
const COMPLETION_SNAPSHOT_BUDGET: Duration = Duration::from_secs(5);

fn completion_snapshot_deadline() -> Instant {
    Instant::now() + COMPLETION_SNAPSHOT_BUDGET
}

fn poll_until<T>(
    deadline: Instant,
    mut poll: impl FnMut() -> std::io::Result<Option<T>>,
) -> std::io::Result<T> {
    loop {
        if let Some(value) = poll()? {
            return Ok(value);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "subprocess did not become observable before cleanup deadline",
            ));
        }
        std::thread::sleep(Duration::from_millis(10).min(deadline.saturating_duration_since(now)));
    }
}

fn wait_child_until(
    child: &mut Child,
    deadline: Instant,
) -> std::io::Result<std::process::ExitStatus> {
    poll_until(deadline, || child.try_wait())
}

/// Shell validation rule for registry PIDs (`^[1-9][0-9]*$`): positive,
/// no leading zero, all digits. Ported as a pure predicate so the
/// update-lock slice (which deals in FOREIGN pids) shares the rule.
pub fn valid_pid(text: &str) -> bool {
    !text.is_empty() && text.as_bytes()[0] != b'0' && text.bytes().all(|b| b.is_ascii_digit())
}

/// Owned temporary paths awaiting teardown.
#[derive(Debug, Default)]
pub struct Registry {
    paths: Vec<PathBuf>,
    running: bool,
}

impl Registry {
    /// Empty registry.
    pub fn new() -> Self {
        Registry::default()
    }

    /// Register a temp path for removal at cleanup. Empty paths are a
    /// usage error (shell exit 2), like the shell registry.
    pub fn register_path(&mut self, path: &Path) -> Result<()> {
        if path.as_os_str().is_empty() {
            return Err(Error::Usage {
                message: "cleanup path must not be empty",
            });
        }
        self.paths.push(path.to_path_buf());
        Ok(())
    }

    /// Forget a path without removing it.
    pub fn unregister_path(&mut self, path: &Path) {
        self.paths.retain(|owned| owned != path);
    }

    /// Number of registered paths (for tests).
    pub fn path_count(&self) -> usize {
        self.paths.len()
    }

    /// Remove one owned path now, mirroring
    /// `_dot_cleanup_remove_path`: unregister first so a path recreated
    /// after removal cannot be deleted by a later cleanup as though it
    /// were still the original object; on failure RE-REGISTER (the path
    /// is still ours and must not leak) and report the error.
    pub fn remove_path(&mut self, path: &Path) -> Result<()> {
        self.unregister_path(path);
        match remove_one(path) {
            Ok(()) => Ok(()),
            Err(source) => {
                self.paths.push(path.to_path_buf());
                Err(Error::Io {
                    context: "cleanup could not remove path",
                    source,
                })
            }
        }
    }

    /// Remove every registered path (individual path failures do not
    /// abort the pass, like the shell's `|| true`). A reentrant call while
    /// running returns immediately (shell: `[[ RUNNING -eq 0 ]] ||
    /// return 0`).
    pub fn cleanup(&mut self) {
        if self.running {
            return;
        }
        self.running = true;
        let paths = std::mem::take(&mut self.paths);
        for path in &paths {
            let _ = remove_one(path);
        }
        self.running = false;
    }
}

/// `rm -rf` for one path: symlinks remove the LINK (never the target),
/// directories remove recursively, anything else removes as a file.
/// Missing paths are success (shell `rm -rf` semantics).
fn remove_one(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
        Ok(meta) => {
            if meta.file_type().is_symlink() || meta.file_type().is_file() {
                std::fs::remove_file(path)
            } else if meta.file_type().is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                // Sockets, fifos, devices: unlink like `rm`.
                std::fs::remove_file(path)
            }
        }
    }
}

/// Deliver a signal to a positive process identity held by the caller.
pub(crate) fn signal_pid(pid: u32, signal: i32) {
    if let Some(pid) = i32::try_from(pid).ok().filter(|pid| *pid > 0) {
        // SAFETY: positive PID, no pointer arguments. Callers retain ownership.
        unsafe { libc::kill(pid, signal) };
    }
}

/// Deliver a signal to the group of an unreaped owned leader.
#[cfg(test)]
pub(crate) fn signal_group(pid: u32, signal: i32) {
    let _ = signal_group_result(pid, signal);
}

fn signal_group_result(pid: u32, signal: i32) -> std::io::Result<bool> {
    if let Some(pid) = i32::try_from(pid).ok().filter(|pid| *pid > 0) {
        // SAFETY: only the explicitly owned group is addressed.
        if unsafe { libc::kill(-pid, signal) } == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        // EPERM means no group member accepted the signal. Any live owned
        // member is same-uid signalable (stopped members queue the signal,
        // zombies accept it), so a fully unsignalable group holds nothing
        // owned: the pgid is stale or reused by a foreign group. Report
        // undelivered without failing teardown; the shell reference ignores
        // group-kill errors the same way (`|| true`) and verifies absence
        // through snapshots instead of signal delivery.
        if error.raw_os_error() == Some(libc::EPERM) {
            return Ok(false);
        }
        return Err(error);
    }
    Ok(false)
}

/// Effective process identity, never an environment-provided value.
pub(crate) fn euid() -> u32 {
    // SAFETY: get effective uid has no preconditions.
    unsafe { libc::geteuid() }
}

/// Bash fixture: start a process that leaves the leader's group, closes every
/// inherited descriptor (an open one would keep the session's lease and turn a
/// refusal into an unproven cleanup), and writes its PID to the file `$1`. It
/// outlasts any teardown, so the test has to kill it.
#[cfg(all(test, target_os = "macos"))]
pub(crate) const ESCAPED_MEMBER: &str = r#"python3 -c 'import os, sys, time
os.setpgid(0, 0)
os.closerange(3, 4096)
open(sys.argv[1], "w").write(str(os.getpid()))
time.sleep(60)' "$1" </dev/null >/dev/null 2>&1 & until [[ -s $1 ]]; do sleep 0.01; done"#;

/// Conservative foreign-process liveness for stale-directory pruning.
pub(crate) fn alive(pid: i32) -> bool {
    // SAFETY: positive PID and signal zero only probe existence.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

const SIGNAL_CLOSED: i32 = -1;
static INTERRUPTED: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static CLEANUP_INCOMPLETE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static ACTIVE_HANDLERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SIGNAL_OWNER: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(any(target_os = "linux", target_os = "android"))]
static ADOPTED_ZOMBIE_REAPER: std::sync::Mutex<()> = std::sync::Mutex::new(());
static STATUS_CHILD_FORK_REGISTRATION: std::sync::Mutex<()> = std::sync::Mutex::new(());
const HANDLED_SIGNALS: [i32; 4] = [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];

#[cfg(test)]
thread_local! {
    /// Deterministic performance seam: a normal owned child must not require
    /// a host-wide `/proc` walk for each stable-empty observation.
    static GLOBAL_PROCESS_SNAPSHOT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
static FORCE_PIDFD_UNAVAILABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
static FORCE_PROC_SNAPSHOT_UNAVAILABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
static FORCE_FALLBACK_PROCESS_INFO_UNAVAILABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
static FORCE_KILL_VERIFY_TIMEOUT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Makes the post-kill lease wait report "closed" immediately, as when a
/// SIGKILLed holder has closed its files but has not yet become a zombie.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
static FORCE_KILL_VERIFY_CLOSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
static RETAINED_GROUP_KILL_VERIFIES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// PID whose ownership decisions `Session::observe_snapshot` and the signal
/// rounds record into [`ADOPTION_TRACE`]; zero leaves tracing unarmed.
///
/// Only the closed-lease cancellation fixture arms it, from its helper
/// process, once its escaped `sleep` PID is known. That fixture has failed
/// on fresh CI VMs by finishing an `Interrupted` teardown with the `sleep`
/// alive, never claimed and never signaled, and no local run reproduces
/// it. The trace makes the next failure name which ownership check missed
/// the process. It is a process-wide static rather than a thread-local
/// because the fixture's sender thread learns the PID while the supervisor
/// walks on the test thread; every other test leaves it at zero, and
/// non-test builds do not contain it.
#[cfg(all(test, target_os = "linux"))]
static ADOPTION_TRACE_TARGET: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// The rendered trace for [`ADOPTION_TRACE_TARGET`].
#[cfg(all(test, target_os = "linux"))]
static ADOPTION_TRACE: std::sync::Mutex<AdoptionTrace> = std::sync::Mutex::new(AdoptionTrace {
    lines: Vec::new(),
    walks: 0,
    run: None,
});

/// Trace lines plus the bookkeeping that folds repeated walks into one line.
/// A survivor that stays owned can keep the KILL phase walking for seconds,
/// and one line per identical walk would bury the assertion message.
#[cfg(all(test, target_os = "linux"))]
struct AdoptionTrace {
    lines: Vec<String>,
    walks: usize,
    /// The first walk number and body of the last line, while that line is
    /// still a run of identical walks.
    run: Option<(usize, String)>,
}

/// Start tracing `pid`, discarding any earlier trace.
#[cfg(all(test, target_os = "linux"))]
fn arm_adoption_trace(pid: u32) {
    let mut trace = ADOPTION_TRACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    trace.lines.clear();
    trace.walks = 0;
    trace.run = None;
    ADOPTION_TRACE_TARGET.store(pid, std::sync::atomic::Ordering::SeqCst);
}

/// The armed PID, if any.
#[cfg(all(test, target_os = "linux"))]
fn adoption_trace_target() -> Option<u32> {
    match ADOPTION_TRACE_TARGET.load(std::sync::atomic::Ordering::SeqCst) {
        0 => None,
        pid => Some(pid),
    }
}

/// Record one delivery event; it also ends any run of identical walks.
#[cfg(all(test, target_os = "linux"))]
fn record_adoption_trace(line: String) {
    let mut trace = ADOPTION_TRACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    trace.run = None;
    trace.lines.push(line);
}

/// Record one observation, numbered among the observations so far, folding
/// it into the previous line when nothing changed since that walk.
#[cfg(all(test, target_os = "linux"))]
fn record_adoption_walk(walk: &AdoptionWalk) {
    let mut trace = ADOPTION_TRACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    trace.walks += 1;
    let index = trace.walks;
    let body = walk.render();
    match trace.run.take() {
        Some((first, previous)) if previous == body => {
            if let Some(line) = trace.lines.last_mut() {
                *line = format!("walks {first}-{index}: {body}");
            }
            trace.run = Some((first, body));
        }
        _ => {
            trace.lines.push(format!("walk {index}: {body}"));
            trace.run = Some((index, body));
        }
    }
}

/// The trace recorded since [`arm_adoption_trace`].
#[cfg(all(test, target_os = "linux"))]
fn adoption_trace() -> Vec<String> {
    ADOPTION_TRACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .lines
        .clone()
}

/// Why `process_boundary` did not match the traced PID, read again
/// moments after the walk's own read: the environ size, the marker it
/// carries, and the boundary the session expected, or the read error.
#[cfg(all(test, target_os = "linux"))]
fn environ_diagnosis(pid: u32, expected: &str) -> String {
    match std::fs::read(format!("/proc/{pid}/environ")) {
        Err(error) => format!("reread error ({error})"),
        Ok(bytes) => {
            let marker = boundary_tokens(&bytes).map(|tokens| {
                tokens
                    .iter()
                    .map(|token| String::from_utf8_lossy(token).into_owned())
                    .collect::<Vec<_>>()
                    .join(":")
            });
            format!(
                "reread {} bytes, marker={}, expected={expected}, env_end_unset={}",
                bytes.len(),
                marker.as_deref().unwrap_or("none"),
                environ_not_built(&Path::new("/proc").join(pid.to_string()))
            )
        }
    }
}

/// What one `observe_snapshot` call decided about the traced PID.
///
/// The topology, retained-status, and registered-leader fields are filled
/// whenever the row is present. The adoption fields stay `-` when no pass
/// reached that check (the row was owned or pre-filtered first), so a
/// missing value is itself a clue. Each fixpoint pass overwrites what it
/// evaluates, so the values shown are the ones the final decision used.
#[cfg(all(test, target_os = "linux"))]
#[derive(Default)]
struct AdoptionWalk {
    leader: String,
    row: Option<String>,
    inherited: Option<bool>,
    direct_adoptee: Option<bool>,
    prefiltered: bool,
    retained_status: Option<bool>,
    registered_leader: Option<bool>,
    boundary_lookup: Option<bool>,
    boundary: Option<String>,
    environ: Option<String>,
    lease_lookup: Option<bool>,
    lease_held: Option<bool>,
    /// For a Pending row: whether it could be this session's orphan, and
    /// so held the walk (subject to the grace).
    pending_scope: Option<bool>,
    owned: bool,
    claim: Option<String>,
    empty: bool,
}

#[cfg(all(test, target_os = "linux"))]
impl AdoptionWalk {
    fn render(&self) -> String {
        fn show<T: std::fmt::Display>(value: &Option<T>) -> String {
            value
                .as_ref()
                .map_or_else(|| "-".to_string(), ToString::to_string)
        }
        let Some(row) = &self.row else {
            // A claimed member can drop out of a walk; its kernel refresh
            // still lands in `claim`.
            return format!(
                "leader={} row=absent claim={} session_empty={}",
                self.leader,
                show(&self.claim),
                self.empty
            );
        };
        format!(
            "leader={} row=[{row}] inherited={} direct_adoptee={} prefiltered={} \
             retained_status={} registered_leader={} boundary_lookup={} boundary={} \
             environ={} lease_lookup={} lease_held={} pending_scope={} owned={} claim={} \
             session_empty={}",
            self.leader,
            show(&self.inherited),
            show(&self.direct_adoptee),
            self.prefiltered,
            show(&self.retained_status),
            show(&self.registered_leader),
            show(&self.boundary_lookup),
            show(&self.boundary),
            show(&self.environ),
            show(&self.lease_lookup),
            show(&self.lease_held),
            show(&self.pending_scope),
            self.owned,
            show(&self.claim),
            self.empty,
        )
    }
}

/// Hold process-wide signal-handler ownership without installing handlers.
/// Every test that installs handlers (and so can latch [`received_signal`])
/// holds this lock for the guard's lifetime, so a holder observes no latch
/// until it drops the returned guard. See
/// [`crate::memo::probe_cache_test_gate`].
#[cfg(test)]
pub(crate) fn hold_signal_ownership_for_test() -> std::sync::MutexGuard<'static, ()> {
    SIGNAL_OWNER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether another thread currently owns the signal handlers.
#[cfg(test)]
pub(crate) fn signal_ownership_is_held_for_test() -> bool {
    matches!(
        SIGNAL_OWNER.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    )
}

#[cfg(test)]
pub(crate) fn reset_global_process_snapshot_calls() {
    GLOBAL_PROCESS_SNAPSHOT_CALLS.with(|calls| calls.set(0));
}

#[cfg(test)]
pub(crate) fn global_process_snapshot_calls() -> usize {
    GLOBAL_PROCESS_SNAPSHOT_CALLS.with(std::cell::Cell::get)
}

extern "C" fn interrupted(signal: i32) {
    // A signal handler must neither allocate nor lock nor touch owned resources.
    ACTIVE_HANDLERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let _ = INTERRUPTED.compare_exchange(
        0,
        signal,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst,
    );
    ACTIVE_HANDLERS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
}

/// Process-local handler guard. Process-wide dispositions admit only one owner
/// even when public command entry points are invoked by concurrent threads.
pub(crate) struct Signals {
    previous: Vec<(i32, libc::sigaction)>,
    previous_sigchld: Option<libc::sigaction>,
    _owner: Option<std::sync::MutexGuard<'static, ()>>,
    restore: bool,
    active: bool,
}

impl Signals {
    /// Own cancellation for a low-level real process entry without constructing
    /// an application runtime or installing its configuration/output adapters.
    pub(crate) fn for_process_entry() -> std::io::Result<Self> {
        Self::install_with_restore(false)
    }

    #[cfg(test)]
    pub(crate) fn install() -> std::io::Result<Self> {
        Self::install_with_restore(true)
    }

    /// Own signals only for a real process entry. Embedded invocations are
    /// signal-neutral and isolate through [`crate::app::run`] instead.
    pub(crate) fn for_runtime(runtime: &crate::app::Runtime) -> std::io::Result<Self> {
        if runtime.is_process_entry() {
            Self::install_with_restore(false)
        } else {
            Ok(Self {
                previous: Vec::new(),
                previous_sigchld: None,
                _owner: None,
                restore: false,
                active: false,
            })
        }
    }

    fn install_with_restore(restore: bool) -> std::io::Result<Self> {
        let owner = SIGNAL_OWNER
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        INTERRUPTED.store(0, std::sync::atomic::Ordering::SeqCst);
        CLEANUP_INCOMPLETE.store(false, std::sync::atomic::Ordering::SeqCst);
        OUTWARD_WRITE_ABORTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let mut guard = Self {
            previous: Vec::new(),
            previous_sigchld: None,
            _owner: Some(owner),
            // A partial install must restore what it changed on error. Switch
            // to process-lifetime ownership only after all actions succeed.
            restore: true,
            active: true,
        };
        for signal in HANDLED_SIGNALS {
            // SAFETY: zero initialization is valid for sigaction, the mask is
            // initialized explicitly, and saved actions outlive each call.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                let mut previous: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = interrupted as *const () as usize;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(signal, &action, &mut previous) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                guard.previous.push((signal, previous));
            }
        }
        // The supervisor must retain child statuses even if its caller used
        // SIG_IGN or SA_NOCLDWAIT. Preserve those exec-visible semantics for
        // authorized targets, then install a plain default action internally.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut previous: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(libc::SIGCHLD, &action, &mut previous) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            TARGET_SIGCHLD_IGNORED.store(
                previous.sa_sigaction == libc::SIG_IGN,
                std::sync::atomic::Ordering::SeqCst,
            );
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let inherited_flags = previous.sa_flags & libc::SA_NOCLDWAIT;
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let inherited_flags = 0;
            TARGET_SIGCHLD_FLAGS.store(inherited_flags, std::sync::atomic::Ordering::SeqCst);
            guard.previous_sigchld = Some(previous);
        }
        guard.restore = restore;
        Ok(guard)
    }

    pub(crate) fn received(&self) -> Option<i32> {
        self.active.then(received_signal).flatten()
    }

    /// Wrap an output sink so a handled signal can break a blocked write.
    pub(crate) fn writer<'a>(&'a self, inner: &'a mut dyn std::io::Write) -> SignalWriter<'a> {
        SignalWriter {
            inner,
            signals: self,
        }
    }

    /// Restore the caller's dispositions and return the final command status
    /// without losing a signal in the load-versus-restore window.
    pub(crate) fn finish(self, code: i32) -> i32 {
        let owns_process_signals = self.active;
        let signal = self.finish_signal();
        if owns_process_signals && CLEANUP_INCOMPLETE.load(std::sync::atomic::Ordering::SeqCst) {
            CLEANUP_INCOMPLETE_STATUS
        } else {
            signal.map_or(code, |signal| 128 + signal)
        }
    }

    fn finish_signal(mut self) -> Option<i32> {
        self.close()
    }

    fn close(&mut self) -> Option<i32> {
        if !self.active {
            return None;
        }
        let mut blocked = BlockedLaunchSignals::install().ok();
        // Blocking on the owner thread turns a delivery during disposition
        // handoff into a pending signal instead of discarding it. Callbacks on
        // another thread remain visible through the atomic latch.
        while ACTIVE_HANDLERS.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
        record_pending_signal();
        if self.restore {
            self.restore();
            while ACTIVE_HANDLERS.load(std::sync::atomic::Ordering::SeqCst) != 0 {
                std::thread::yield_now();
            }
            // A signal delivered while its old action was still installed is
            // either latched by that callback or pending on this blocked
            // thread. Consume both before returning ownership to the caller.
            record_pending_signal();
            let received =
                match INTERRUPTED.swap(SIGNAL_CLOSED, std::sync::atomic::Ordering::SeqCst) {
                    signal if signal > 0 => Some(signal),
                    _ => None,
                };
            if let Some(mask) = blocked.as_mut() {
                let _ = mask.restore();
            }
            self.active = false;
            return received;
        } else {
            // Process entry keeps the capture actions and blocked mask until
            // `exit_process` installs terminal handlers and calls `_exit`.
            // A signal in that handoff is either latched on another thread or
            // remains pending on this one; neither can disappear as SIG_IGN.
            self.previous.clear();
            self.previous_sigchld.take();
            if let Some(mask) = blocked.take() {
                mask.keep_blocked();
            }
        }
        self.active = false;
        match INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst) {
            signal if signal > 0 => Some(signal),
            _ => None,
        }
    }

    fn restore(&mut self) {
        for (signal, action) in self.previous.drain(..) {
            // SAFETY: restore the exact initialized action saved at install.
            unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) };
        }
        if let Some(action) = self.previous_sigchld.take() {
            // SAFETY: restore the exact action captured before supervision.
            unsafe { libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) };
        }
    }
}

/// Latch a handled signal that waits on this thread, and leave it pending.
/// Safe to repeat: unlike [`record_pending_signal`] it never touches a
/// disposition, so a signal that arrives in between cannot get lost.
fn latch_pending_signal() {
    // SAFETY: both calls only access the initialized local set.
    let signal = unsafe {
        let mut pending: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut pending);
        if libc::sigpending(&mut pending) != 0 {
            return;
        }
        HANDLED_SIGNALS
            .into_iter()
            .find(|signal| libc::sigismember(&pending, *signal) == 1)
    };
    if let Some(signal) = signal {
        let _ = INTERRUPTED.compare_exchange(
            0,
            signal,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        );
    }
}

fn record_pending_signal() {
    // The caller blocks every handled signal before entering this loop.
    // sigtimedwait consumes all currently pending instances so restoring a
    // caller's disposition cannot deliver a signal that this owner already
    // incorporated into its result.
    #[cfg(target_os = "linux")]
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in HANDLED_SIGNALS {
            libc::sigaddset(&mut set, signal);
        }
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let signal = libc::sigtimedwait(&set, &mut info, &timeout);
            if signal > 0 {
                let _ = INTERRUPTED.compare_exchange(
                    0,
                    signal,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                );
                continue;
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                _ => break,
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    drain_pending_signals_without_sigtimedwait();
}

/// Pending-signal drain for platforms without `sigtimedwait` (macOS, and
/// Android below the API level that provides it): `sigpending` observes the
/// blocked set, the first pending handled signal is latched, and a brief
/// SIG_IGN round-trip consumes every pending instance before the saved
/// dispositions are restored. A signal arriving inside the round-trip window
/// is discarded instead of staying pending; teardown still converges because
/// the owner either already latched an instance or re-observes on its next
/// drain. Compiled on Linux for direct test coverage only.
#[cfg(any(test, not(target_os = "linux")))]
fn drain_pending_signals_without_sigtimedwait() {
    // SAFETY: all sets and actions name initialized local storage; the
    // caller blocks every handled signal, so observation here cannot race
    // delivery to this thread.
    unsafe {
        let mut pending: libc::sigset_t = std::mem::zeroed();
        if libc::sigpending(&mut pending) != 0 {
            return;
        }
        for signal in HANDLED_SIGNALS {
            if libc::sigismember(&pending, signal) > 0 {
                let _ = INTERRUPTED.compare_exchange(
                    0,
                    signal,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                );
                break;
            }
        }
        for signal in HANDLED_SIGNALS {
            let mut saved: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut saved) != 0 {
                continue;
            }
            let mut ignore: libc::sigaction = std::mem::zeroed();
            ignore.sa_sigaction = libc::SIG_IGN;
            libc::sigemptyset(&mut ignore.sa_mask);
            if libc::sigaction(signal, &ignore, std::ptr::null_mut()) != 0 {
                continue;
            }
            // Discarding is complete once SIG_IGN is installed; restore the
            // exact disposition saved above (normally the owner's latch).
            libc::sigaction(signal, &saved, std::ptr::null_mut());
        }
    }
}

extern "C" fn terminal_signal(signal: i32) {
    let code = if CLEANUP_INCOMPLETE.load(std::sync::atomic::Ordering::SeqCst) {
        CLEANUP_INCOMPLETE_STATUS
    } else {
        match INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst) {
            first if first > 0 => 128 + first,
            _ => 128 + signal,
        }
    };
    // SAFETY: `_exit` is async-signal-safe and terminates without running
    // destructors from a signal context.
    unsafe { libc::_exit(code) }
}

/// Complete the real process-entry signal handoff without a disposition gap.
/// All output must already be flushed before this function is called.
#[doc(hidden)]
pub fn exit_process(code: i32) -> ! {
    exit_process_with_hook(code, |_| {})
}

fn exit_process_with_hook(code: i32, mut after_install: impl FnMut(i32)) -> ! {
    let blocked = BlockedLaunchSignals::install().ok();
    while ACTIVE_HANDLERS.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        std::thread::yield_now();
    }
    record_pending_signal();
    for signal in HANDLED_SIGNALS {
        // SAFETY: zero initialization is valid for sigaction; every installed
        // terminal action calls only atomics and `_exit`.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = terminal_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
        after_install(signal);
    }
    record_pending_signal();
    let final_code = if CLEANUP_INCOMPLETE.load(std::sync::atomic::Ordering::SeqCst) {
        CLEANUP_INCOMPLETE_STATUS
    } else {
        match INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst) {
            signal if signal > 0 => 128 + signal,
            _ => code,
        }
    };
    if blocked.is_some() {
        // Process entry deliberately unblocks the handled set rather than
        // restoring a caller mask: a signal arriving after the final pending
        // check must run `terminal_signal` before the fallback `_exit`.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for signal in HANDLED_SIGNALS {
                libc::sigaddset(&mut set, signal);
            }
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        }
    }
    // SAFETY: this is the terminal process-entry handoff; output has already
    // been flushed and no Rust destructor is part of the public contract.
    unsafe { libc::_exit(final_code) }
}

/// Replace the process image with `command` at the end of a real process
/// entry, the exec counterpart of [`exit_process`]. All output must already
/// be drained. Returns only on failure: an `Interrupted` error when a handled
/// signal latched first (the caller's [`exit_process`] then reports
/// `128 + signal`), otherwise the exec error.
///
/// The new image must start with the signal state its own entry expects.
/// Process entry leaves the handled set blocked with Dot's capture handler
/// installed, and an exec would carry the blocked mask over. So, still
/// blocked, the handled signals return to their default actions and SIGCHLD
/// to the caller's exec-visible policy (a pending signal cannot run the
/// capture handler and vanish at exec), and only then is the set unblocked:
/// a signal in the last instant takes its default action, as it would before
/// the new entry installs its own handlers.
pub(crate) fn exec_process(command: &mut Command) -> std::io::Error {
    use std::os::unix::process::CommandExt as _;

    let blocked = BlockedLaunchSignals::install().ok();
    while ACTIVE_HANDLERS.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        std::thread::yield_now();
    }
    record_pending_signal();
    if received_signal().is_some() || CLEANUP_INCOMPLETE.load(std::sync::atomic::Ordering::SeqCst) {
        return std::io::ErrorKind::Interrupted.into();
    }
    // SAFETY: only process-wide dispositions change; every pointer names
    // local storage.
    let error = match unsafe { reset_child_signal_dispositions() } {
        // A capture handler still running on another thread can have latched
        // a signal after the drain above; the exec would lose it.
        Ok(()) if signal_latched_after_reset() => std::io::ErrorKind::Interrupted.into(),
        Ok(()) => {
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                for signal in HANDLED_SIGNALS {
                    libc::sigaddset(&mut set, signal);
                }
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            }
            command.exec()
        }
        Err(error) => error,
    };
    // No exec happened: latch signals again until `exit_process` takes over,
    // keep the handled set blocked as process entry left it (`blocked`
    // restores that mask when dropped), and ignore SIGPIPE again as the Rust
    // runtime does (`Command::exec` resets it before `execvp`), so a closed
    // stderr fails the caller's diagnostic write instead of killing it.
    // SAFETY: as in `Signals::install_with_restore`.
    unsafe {
        for signal in HANDLED_SIGNALS {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = interrupted as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    drop(blocked);
    error
}

/// Whether a handled signal latched while dispositions were being reset for
/// an exec, once every capture handler already running has returned.
fn signal_latched_after_reset() -> bool {
    while ACTIVE_HANDLERS.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        std::thread::yield_now();
    }
    // One may also be pending on this (still blocked) thread since the
    // first drain; unblocking would deliver it with its default action.
    record_pending_signal();
    received_signal().is_some()
}

/// A writer that turns a latched signal into a non-retriable I/O error.
///
/// `write_all` retries `Interrupted`, so returning that error kind would leave
/// a command stuck when its consumer stops reading. `Other` escapes the retry
/// loop; the owning [`Signals`] guard then converts the command result to the
/// conventional signal status.
pub(crate) struct SignalWriter<'a> {
    inner: &'a mut dyn std::io::Write,
    signals: &'a Signals,
}

impl std::io::Write for SignalWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.signals.received().is_some() {
            return Err(signal_io_error());
        }
        match self.inner.write(bytes) {
            Err(error)
                if error.kind() == std::io::ErrorKind::Interrupted
                    && self.signals.received().is_some() =>
            {
                Err(signal_io_error())
            }
            result => result,
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.signals.received().is_some() {
            return Err(signal_io_error());
        }
        match self.inner.flush() {
            Err(error)
                if error.kind() == std::io::ErrorKind::Interrupted
                    && self.signals.received().is_some() =>
            {
                Err(signal_io_error())
            }
            result => result,
        }
    }
}

fn signal_io_error() -> std::io::Error {
    std::io::Error::other("interrupted by signal")
}

/// Return the signal captured by the invocation owner, if any.
///
/// Worker threads cannot borrow the guard that owns the process handler, but
/// they must still stop their isolated child sessions before the top-level
/// command returns the conventional `128 + signal` status.
pub(crate) fn received_signal() -> Option<i32> {
    match INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst) {
        signal if signal > 0 => Some(signal),
        _ => None,
    }
}

pub(crate) fn cleanup_incomplete() -> bool {
    CLEANUP_INCOMPLETE.load(std::sync::atomic::Ordering::SeqCst)
}

/// Whether the process-descriptor adapter observed a handled signal. This is
/// public only for the package binary's unbuffered writer.
#[doc(hidden)]
pub fn outward_write_interrupted() -> bool {
    received_signal().is_some()
}

/// Whether a subprocess deadline has cancelled waiting on a backpressured
/// process descriptor. Regular-file output remains safe to finish.
#[doc(hidden)]
pub fn outward_write_aborted() -> bool {
    OUTWARD_WRITE_ABORTED.load(std::sync::atomic::Ordering::Acquire)
}

/// Whether a deadline ever cancelled outward writes. Unlike
/// [`outward_write_aborted`] this outlives [`resume_outward_writes`]: a sink
/// that was stuck once must not hold the end of the process either.
static OUTWARD_WRITES_CUT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn abort_outward_writes() {
    OUTWARD_WRITES_CUT.store(true, std::sync::atomic::Ordering::Release);
    OUTWARD_WRITE_ABORTED.store(true, std::sync::atomic::Ordering::Release);
}

pub(crate) fn resume_outward_writes() {
    OUTWARD_WRITE_ABORTED.store(false, std::sync::atomic::Ordering::Release);
}

const OUTPUT_RELAY_PAYLOAD_BYTES: usize = 512;
const OUTPUT_RELAY_FINISH: u8 = 0;

struct ProcessOutputChannel {
    sender: std::os::unix::net::UnixDatagram,
    failed: std::sync::atomic::AtomicBool,
    used: std::sync::atomic::AtomicBool,
}

/// One process-entry output stream backed by an independently killable relay.
///
/// The caller-facing write never touches the external descriptor. Small
/// datagrams are sent nonblocking to a private socket instead, so another
/// writer consuming readiness on the caller's pipe, a slow device/FUSE file,
/// or an indefinitely blocked sink cannot trap the supervising process in a
/// write syscall after cancellation or a provider deadline.
pub struct ProcessRelayWriter {
    channel: Option<std::sync::Arc<Mutex<ProcessOutputChannel>>>,
    fallback: Option<std::sync::Arc<Mutex<ProcessOutputChannel>>>,
    target: u8,
    present_at_entry: bool,
    failed: bool,
}

impl std::io::Write for ProcessRelayWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.failed || !self.present_at_entry {
            self.failed = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "process output descriptor was closed at entry",
            ));
        }
        if outward_write_interrupted() || outward_write_aborted() {
            if let Some(channel) = &self.channel {
                channel
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .failed
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            self.failed = self.fallback.is_none();
            return Err(std::io::Error::other("outward write cancelled"));
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let primary_failed = self.channel.as_ref().is_none_or(|channel| {
            channel
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .failed
                .load(std::sync::atomic::Ordering::Acquire)
        });
        let count = bytes.len().min(OUTPUT_RELAY_PAYLOAD_BYTES);
        let mut packet = [0u8; OUTPUT_RELAY_PAYLOAD_BYTES + 1];
        packet[0] = self.target;
        packet[1..count + 1].copy_from_slice(&bytes[..count]);
        if !primary_failed {
            if let Some(channel) = &self.channel {
                match send_process_output_record(channel, &packet[..count + 1]) {
                    Ok(()) => return Ok(count),
                    Err(ProcessOutputRecordError::Cancelled(error)) => {
                        channel
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .failed
                            .store(true, std::sync::atomic::Ordering::Release);
                        self.failed = self.fallback.is_none();
                        return Err(error);
                    }
                    Err(ProcessOutputRecordError::Failed(error)) if self.fallback.is_none() => {
                        self.failed = true;
                        return Err(error);
                    }
                    Err(ProcessOutputRecordError::Failed(_)) => {}
                }
            }
        }
        let Some(fallback) = &self.fallback else {
            self.failed = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "process output relay is unavailable",
            ));
        };
        match send_process_output_record(fallback, &packet[..count + 1]) {
            Ok(()) => Ok(count),
            Err(ProcessOutputRecordError::Cancelled(error)) => Err(error),
            Err(ProcessOutputRecordError::Failed(error)) => {
                self.failed = true;
                Err(error)
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let channel_failed = self.channel.as_ref().is_none_or(|channel| {
            channel
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .failed
                .load(std::sync::atomic::Ordering::Acquire)
        });
        let fallback_failed = self.fallback.as_ref().is_none_or(|channel| {
            channel
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .failed
                .load(std::sync::atomic::Ordering::Acquire)
        });
        if self.failed
            || (channel_failed && fallback_failed)
            || outward_write_aborted()
            || outward_write_interrupted()
        {
            Err(std::io::Error::other("process output relay failed"))
        } else {
            Ok(())
        }
    }
}

enum ProcessOutputRecordError {
    Cancelled(std::io::Error),
    Failed(std::io::Error),
}

/// True when a nonblocking send on a relay datagram socket was refused only
/// because the receive queue is momentarily full. Linux reports that as
/// `WouldBlock`; Darwin never blocks unix datagram senders and instead reports
/// ENOBUFS (raw 55, surfaced as `Uncategorized`), and a sustained flood can
/// briefly exhaust Darwin mbuf clusters as ENOMEM on an otherwise healthy
/// socket. Every relay send must share this one classification: a site that
/// only knows `WouldBlock` turns ordinary macOS backpressure into a relay
/// failure.
fn output_relay_backpressure(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || matches!(
            error.raw_os_error(),
            Some(code) if code == libc::ENOBUFS || code == libc::ENOMEM
        )
}

fn send_process_output_record(
    channel: &std::sync::Arc<Mutex<ProcessOutputChannel>>,
    packet: &[u8],
) -> std::result::Result<(), ProcessOutputRecordError> {
    loop {
        if outward_write_interrupted() || outward_write_aborted() {
            return Err(ProcessOutputRecordError::Cancelled(std::io::Error::other(
                "outward write cancelled",
            )));
        }
        let channel = channel.lock().unwrap_or_else(|error| error.into_inner());
        if channel.failed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(ProcessOutputRecordError::Failed(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "process output relay failed",
            )));
        }
        match channel.sender.send(packet) {
            Ok(written) if written == packet.len() => {
                channel
                    .used
                    .store(true, std::sync::atomic::Ordering::Release);
                return Ok(());
            }
            Ok(_) => {
                channel
                    .failed
                    .store(true, std::sync::atomic::Ordering::Release);
                return Err(ProcessOutputRecordError::Failed(std::io::Error::other(
                    "process output relay accepted a partial record",
                )));
            }
            // Backpressure retries instead of poisoning the channel; the
            // sleeping retry lets the relay child drain while cancellation
            // still wins at the top of the loop.
            Err(error) if output_relay_backpressure(&error) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                channel
                    .failed
                    .store(true, std::sync::atomic::Ordering::Release);
                return Err(ProcessOutputRecordError::Failed(error));
            }
        }
        drop(channel);
        // One-millisecond backpressure quantum, matching the supervisor
        // tick: macOS default datagram buffers hold only a couple of
        // payloads, so a coarser sleep throttles floods to tens of KB/s
        // and megabyte capture limits never trip before timeouts.
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Retained process-entry stdout/stderr relay owner.
pub struct ProcessOutputRelay {
    primary: Option<ProcessOutputEndpoint>,
    stderr_fallback: Option<ProcessOutputEndpoint>,
    stdout_channel: Option<std::sync::Arc<Mutex<ProcessOutputChannel>>>,
    stderr_channel: Option<std::sync::Arc<Mutex<ProcessOutputChannel>>>,
    stderr_fallback_channel: Option<std::sync::Arc<Mutex<ProcessOutputChannel>>>,
    stdout_present: bool,
    stderr_present: bool,
}

/// Terminal state of the process-entry output boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessOutputFinish {
    /// Every requested record drained and every helper was reaped.
    Complete,
    /// A sink/relay rejected output, but helper cleanup was proven complete.
    OutputFailed,
    /// A relay or watchdog could not be proven stopped and reaped.
    CleanupIncomplete,
}

/// Apply process-cleanup precedence without allowing a pre-existing command
/// failure or cancellation code to hide incomplete relay teardown.
pub fn process_output_status(code: i32, finish: ProcessOutputFinish) -> i32 {
    match finish {
        ProcessOutputFinish::CleanupIncomplete => CLEANUP_INCOMPLETE_STATUS,
        ProcessOutputFinish::OutputFailed if code == 0 => 1,
        ProcessOutputFinish::Complete | ProcessOutputFinish::OutputFailed => code,
    }
}

/// How long the end of the process waits for whoever reads its output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputDrain {
    /// Drop what is queued.
    Discard,
    /// Give the reader the fixed cleanup grace.
    Briefly,
    /// Give the reader one minute, or until a signal arrives.
    Limited,
    /// Wait like any other program that writes to a pipe: until the reader has
    /// taken everything, goes away, or a signal ends the process. Where no
    /// terminal can send one, this is [`Self::Limited`].
    UntilRead,
}

impl OutputDrain {
    /// The wait that fits a command that ended with `code`. `continues` says
    /// that an updated Dot takes over this process, and with it the update
    /// lock.
    pub fn for_status(code: i32, continues: bool) -> Self {
        Self::select(
            code,
            continues,
            outward_write_interrupted() || outward_write_aborted(),
            OUTWARD_WRITES_CUT.load(std::sync::atomic::Ordering::Acquire),
        )
    }

    /// Only a command that ended by itself waits for its reader. After a
    /// cancellation or a deadline, a sink that nobody reads must not keep Dot
    /// alive.
    fn select(code: i32, continues: bool, cancelled: bool, cut: bool) -> Self {
        // A child's signal, which Dot itself did not get. Not SIGHUP: 129 is
        // how Git reports a wrong option.
        let stopped = matches!(code - 128, libc::SIGINT | libc::SIGQUIT | libc::SIGTERM)
            || matches!(code, TIMED_OUT_STATUS | CLEANUP_INCOMPLETE_STATUS);
        if cancelled {
            Self::Discard
        } else if stopped || cut {
            Self::Briefly
        } else if continues {
            Self::Limited
        } else {
            Self::UntilRead
        }
    }
}

/// How long a finished command waits for its reader where it must not wait
/// forever: in a cron job or a hook nobody can press Ctrl-C, and an update that
/// continues in the new Dot still has work to do.
const READER_LIMIT: Duration = Duration::from_secs(60);

/// Whether this process has a controlling terminal, whatever its standard
/// streams are: Ctrl-C comes from there, and Git and SSH ask for passphrases
/// there. Cron and services have none.
pub(crate) fn has_controlling_terminal() -> bool {
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open("/dev/tty")
        .is_ok()
}

/// When the end of the process stops waiting for its output.
struct OutputDrainLimit {
    deadline: Option<Instant>,
    /// A signal ends the wait too: set while waiting for a reader, not during
    /// the cleanup grace, which is short and often follows a signal.
    interruptible: bool,
}

impl OutputDrainLimit {
    fn new(drain: OutputDrain, attended: impl FnOnce() -> bool) -> Self {
        let interruptible = matches!(drain, OutputDrain::Limited | OutputDrain::UntilRead);
        let deadline = match drain {
            OutputDrain::Discard | OutputDrain::Briefly => Some(cleanup_deadline()),
            OutputDrain::UntilRead if attended() => None,
            OutputDrain::Limited | OutputDrain::UntilRead => Some(Instant::now() + READER_LIMIT),
        };
        Self {
            deadline,
            interruptible,
        }
    }

    /// Stop waiting for the reader: from now on only the cleanup grace counts.
    fn give_up_reader(&mut self) {
        if std::mem::take(&mut self.interruptible) {
            self.deadline = Some(cleanup_deadline());
        }
    }

    fn expired(&self) -> bool {
        if self.interruptible {
            // A finished command leaves the handled signals blocked until the
            // process exits. Without a look at them, neither Ctrl-C nor a plain
            // `kill` could end this wait.
            latch_pending_signal();
            if outward_write_interrupted() {
                return true;
            }
        }
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

struct ProcessOutputEndpoint {
    channel: Option<std::sync::Arc<Mutex<ProcessOutputChannel>>>,
    lifetime_writer: Option<std::os::unix::net::UnixStream>,
    child: Option<libc::pid_t>,
    registration: Option<StatusChildRegistration>,
}

fn open_process_descriptors() -> std::io::Result<Vec<i32>> {
    let directory = if Path::new("/proc/self/fd").is_dir() {
        Path::new("/proc/self/fd")
    } else {
        Path::new("/dev/fd")
    };
    let mut descriptors = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Ok(descriptor) = name.parse::<i32>() {
            descriptors.push(descriptor);
        }
    }
    Ok(descriptors)
}

fn close_process_descriptors_except(descriptors: &[i32], retained: &[i32]) {
    for descriptor in descriptors {
        if *descriptor >= 3 && !retained.contains(descriptor) {
            unsafe { libc::close(*descriptor) };
        }
    }
}

fn snapshot_process_output(
    fd: i32,
    present_at_entry: bool,
) -> std::io::Result<Option<std::os::fd::OwnedFd>> {
    use std::os::fd::FromRawFd as _;

    if !present_at_entry {
        return Ok(None);
    }
    // F_DUPFD_CLOEXEC both snapshots the exact open file description and
    // guarantees the retained descriptor cannot alias 0, 1, or 2. EBADF is
    // the exec-boundary "closed" state and remains permanent for this writer
    // even if unrelated runtime opens later reuse the numeric descriptor.
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if duplicate >= 0 {
        // SAFETY: fcntl returned a new uniquely owned descriptor.
        return Ok(Some(unsafe {
            std::os::fd::OwnedFd::from_raw_fd(duplicate)
        }));
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EBADF) {
        Ok(None)
    } else {
        Err(error)
    }
}

fn output_relay_child(
    receiver: std::os::unix::net::UnixDatagram,
    _expected_parent: libc::pid_t,
    stdout: Option<std::os::fd::OwnedFd>,
    stderr: Option<std::os::fd::OwnedFd>,
    relay_ready_writer: std::os::unix::net::UnixStream,
) -> ! {
    use std::os::fd::AsRawFd as _;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0
            || libc::getppid() != _expected_parent
        {
            libc::_exit(125);
        }
    }
    unsafe {
        libc::close(libc::STDIN_FILENO);
        for signal in HANDLED_SIGNALS {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_IGN;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                libc::_exit(125);
            }
        }
        libc::close(libc::STDOUT_FILENO);
        libc::close(libc::STDERR_FILENO);
    }
    // Readiness is the authorization boundary for the parent. Publish it only
    // after every fallible child-side lifecycle operation has succeeded; an
    // early marker could otherwise expose an endpoint whose relay dies before
    // it can receive even one record.
    let ready = [1u8; 1];
    if unsafe {
        libc::write(
            relay_ready_writer.as_raw_fd(),
            ready.as_ptr().cast(),
            ready.len(),
        )
    } != 1
    {
        unsafe { libc::_exit(125) };
    }
    drop(relay_ready_writer);
    let mut packet = [0u8; OUTPUT_RELAY_PAYLOAD_BYTES + 1];
    loop {
        let received = unsafe {
            libc::recv(
                receiver.as_raw_fd(),
                packet.as_mut_ptr().cast(),
                packet.len(),
                0,
            )
        };
        if received < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            // Momentary socket-buffer exhaustion (Darwin mbufs, Linux
            // skbuff pressure) surfaces as ENOBUFS/ENOMEM on an
            // otherwise healthy socket. Retry like the parent send
            // side instead of failing the relay: a fatal exit here
            // reads as an outward-sink failure mid-run and rewrites a
            // clean provider 128+signal exit into ordinary status 1.
            if matches!(
                error.raw_os_error(),
                Some(code) if code == libc::ENOBUFS || code == libc::ENOMEM
            ) {
                std::thread::sleep(std::time::Duration::from_millis(1));
                continue;
            }
            unsafe { libc::_exit(1) };
        }
        if received == 1 && packet[0] == OUTPUT_RELAY_FINISH {
            unsafe { libc::_exit(0) };
        }
        if received <= 1 || !matches!(packet[0], 1 | 2) {
            unsafe { libc::_exit(1) };
        }
        let target = match packet[0] {
            1 => stdout.as_ref(),
            2 => stderr.as_ref(),
            _ => None,
        };
        let Some(target) = target else {
            unsafe { libc::_exit(1) };
        };
        let target = target.as_raw_fd();
        let mut offset = 1usize;
        let end = received as usize;
        while offset < end {
            let written =
                unsafe { libc::write(target, packet[offset..end].as_ptr().cast(), end - offset) };
            if written > 0 {
                offset += written as usize;
                continue;
            }
            if written < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                // Same transient backpressure as the receive path
                // above: a loaded host can briefly refuse the sink
                // write without the sink being broken.
                if matches!(
                    error.raw_os_error(),
                    Some(code) if code == libc::ENOBUFS || code == libc::ENOMEM
                ) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
            }
            unsafe { libc::_exit(1) };
        }
    }
}

fn output_relay_watchdog(
    relay: libc::pid_t,
    lifetime_reader: std::os::unix::net::UnixStream,
    relay_ready_reader: std::os::unix::net::UnixStream,
) -> ! {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;

    unsafe {
        libc::close(libc::STDIN_FILENO);
        libc::close(libc::STDOUT_FILENO);
        libc::close(libc::STDERR_FILENO);
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) != 0 {
            libc::_exit(125);
        }
        for handled in HANDLED_SIGNALS {
            action.sa_sigaction = libc::SIG_IGN;
            if libc::sigaction(handled, &action, std::ptr::null_mut()) != 0 {
                libc::_exit(125);
            }
        }
    }
    if lifetime_reader.set_nonblocking(true).is_err()
        || relay_ready_reader.set_nonblocking(true).is_err()
    {
        unsafe { libc::_exit(125) };
    }
    let mut lifetime_reader = lifetime_reader;
    let mut relay_ready_reader = relay_ready_reader;
    let startup_deadline = cleanup_deadline();
    loop {
        let mut ready = [0u8; 1];
        match relay_ready_reader.read(&mut ready) {
            Ok(1) if ready[0] == 1 => break,
            Ok(0) | Ok(_) => {
                unsafe { libc::kill(relay, libc::SIGKILL) };
                unsafe { libc::_exit(125) };
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                unsafe { libc::kill(relay, libc::SIGKILL) };
                unsafe { libc::_exit(125) };
            }
        }
        let mut parent = [0u8; 1];
        match lifetime_reader.read(&mut parent) {
            Ok(0) | Ok(_) => {
                unsafe { libc::kill(relay, libc::SIGKILL) };
                unsafe { libc::_exit(125) };
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                unsafe { libc::kill(relay, libc::SIGKILL) };
                unsafe { libc::_exit(125) };
            }
        }
        let mut status = 0;
        let waited = unsafe { libc::waitpid(relay, &mut status, libc::WNOHANG) };
        if waited != 0 || Instant::now() >= startup_deadline {
            unsafe { libc::kill(relay, libc::SIGKILL) };
            unsafe { libc::_exit(125) };
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(relay_ready_reader);
    let ready = [1u8; 1];
    if unsafe {
        libc::write(
            lifetime_reader.as_raw_fd(),
            ready.as_ptr().cast(),
            ready.len(),
        )
    } != 1
    {
        unsafe { libc::kill(relay, libc::SIGKILL) };
        unsafe { libc::_exit(125) };
    }
    let mut parent_gone_at = None;
    loop {
        let mut status = 0;
        let waited = unsafe { libc::waitpid(relay, &mut status, libc::WNOHANG) };
        if waited == relay {
            let success = parent_gone_at.is_none()
                && libc::WIFEXITED(status)
                && libc::WEXITSTATUS(status) == 0;
            unsafe { libc::_exit(if success { 0 } else { 1 }) };
        }
        if waited < 0 {
            // EINTR is not a relay failure: a signal between the
            // waitpid and its result must retry, not abandon a
            // recv-blocked relay holding stdio fds.
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            unsafe { libc::_exit(1) };
        }
        let mut byte = [0u8; 1];
        match lifetime_reader.read(&mut byte) {
            Ok(0) | Ok(_) => {
                parent_gone_at.get_or_insert_with(Instant::now);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                parent_gone_at.get_or_insert_with(Instant::now);
            }
        }
        if let Some(started) = parent_gone_at {
            unsafe { libc::kill(relay, libc::SIGKILL) };
            if started.elapsed() >= Duration::from_millis(GRACE_ATTEMPTS as u64 * GRACE_INTERVAL_MS)
            {
                unsafe { libc::_exit(125) };
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_output_relay_watchdog(pid: libc::pid_t, deadline: Instant) -> std::io::Result<Option<i32>> {
    loop {
        let mut status = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if waited == pid {
            return Ok(Some(status));
        }
        if waited < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(error);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(10).min(deadline.duration_since(now)));
    }
}

/// Stop one retained relay-watchdog session without ever signalling its raw
/// process-group ID after the leader has been reaped. The first wait is
/// optional so normal Drop can let the watchdog observe lifetime EOF, while
/// startup failures can revoke the whole group immediately.
fn stop_output_relay_watchdog(pid: libc::pid_t, allow_grace: bool) -> bool {
    let first_deadline = if allow_grace {
        cleanup_deadline()
    } else {
        Instant::now()
    };
    match wait_output_relay_watchdog(pid, first_deadline) {
        Ok(Some(_)) => return true,
        Ok(None) => {}
        // ECHILD means an inherited auto-reap policy already released this
        // PID. It is no longer safe to signal the numeric process group.
        Err(_) => return false,
    }
    // The preceding nonblocking wait proved the retained child was not reaped,
    // so its session/process-group ID cannot yet have been reused.
    let _ = signal_group_result(pid as u32, libc::SIGKILL);
    match wait_output_relay_watchdog(pid, cleanup_deadline()) {
        Ok(Some(_)) => true,
        Ok(None) | Err(_) => false,
    }
}

impl ProcessOutputEndpoint {
    fn start(
        stdout: Option<std::os::fd::OwnedFd>,
        stderr: Option<std::os::fd::OwnedFd>,
    ) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd as _;

        let (sender, receiver) = internal_datagram_pair()?;
        let (lifetime_reader, lifetime_writer) = internal_stream_pair()?;
        let (relay_ready_reader, relay_ready_writer) = internal_stream_pair()?;
        sender.set_nonblocking(true)?;
        lifetime_writer.set_nonblocking(true)?;
        let open_descriptors = open_process_descriptors()?;
        let launch = StatusChildLaunch::begin();
        let mut prior_sigchld: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut default_sigchld: libc::sigaction = unsafe { std::mem::zeroed() };
        default_sigchld.sa_sigaction = libc::SIG_DFL;
        unsafe { libc::sigemptyset(&mut default_sigchld.sa_mask) };
        if unsafe { libc::sigaction(libc::SIGCHLD, &default_sigchld, &mut prior_sigchld) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let pid = unsafe { libc::fork() };
        let fork_error = (pid < 0).then(std::io::Error::last_os_error);
        if pid == 0 {
            drop(sender);
            drop(lifetime_writer);
            // Keep both helper processes outside the caller's foreground
            // process group.  The retained watchdog PID then safely anchors
            // a final group KILL on every supported Unix target.
            if unsafe { libc::setsid() } < 0 {
                unsafe { libc::_exit(125) };
            }
            let relay_parent = unsafe { libc::getpid() };
            let relay = unsafe { libc::fork() };
            if relay == 0 {
                drop(lifetime_reader);
                drop(relay_ready_reader);
                let retained = [
                    receiver.as_raw_fd(),
                    stdout.as_ref().map_or(-1, std::os::fd::AsRawFd::as_raw_fd),
                    stderr.as_ref().map_or(-1, std::os::fd::AsRawFd::as_raw_fd),
                    relay_ready_writer.as_raw_fd(),
                ];
                close_process_descriptors_except(&open_descriptors, &retained);
                output_relay_child(receiver, relay_parent, stdout, stderr, relay_ready_writer);
            }
            if relay < 0 {
                unsafe { libc::_exit(125) };
            }
            drop(receiver);
            drop(stdout);
            drop(stderr);
            drop(relay_ready_writer);
            let retained = [lifetime_reader.as_raw_fd(), relay_ready_reader.as_raw_fd()];
            close_process_descriptors_except(&open_descriptors, &retained);
            output_relay_watchdog(relay, lifetime_reader, relay_ready_reader);
        }
        let registration = (pid > 0).then(|| StatusChildRegistration::new(pid as u32));
        drop(stdout);
        drop(stderr);
        let restore_result =
            unsafe { libc::sigaction(libc::SIGCHLD, &prior_sigchld, std::ptr::null_mut()) };
        let restore_error = (restore_result != 0).then(std::io::Error::last_os_error);
        drop(receiver);
        drop(lifetime_reader);
        drop(relay_ready_reader);
        drop(relay_ready_writer);
        drop(launch);
        if let Some(error) = fork_error {
            return Err(error);
        }
        if let Some(error) = restore_error {
            drop(lifetime_writer);
            let _ = stop_output_relay_watchdog(pid, false);
            return Err(error);
        }
        let startup_deadline = cleanup_deadline();
        let mut lifetime_writer = lifetime_writer;
        let mut ready = [0u8; 1];
        loop {
            match std::io::Read::read(&mut lifetime_writer, &mut ready) {
                Ok(1) if ready[0] == 1 => break,
                Ok(0) | Ok(_) => {
                    drop(lifetime_writer);
                    let _ = stop_output_relay_watchdog(pid, false);
                    return Err(std::io::Error::other(
                        "process output relay failed before authorization",
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => {
                    drop(lifetime_writer);
                    let _ = stop_output_relay_watchdog(pid, false);
                    return Err(error);
                }
            }
            let waited = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
            if waited == pid {
                drop(lifetime_writer);
                return Err(std::io::Error::other(
                    "process output relay exited before authorization",
                ));
            }
            if waited < 0 {
                drop(lifetime_writer);
                return Err(std::io::Error::last_os_error());
            }
            if Instant::now() >= startup_deadline {
                drop(lifetime_writer);
                let _ = stop_output_relay_watchdog(pid, false);
                return Err(std::io::Error::other(
                    "process output relay authorization timed out",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let channel = std::sync::Arc::new(Mutex::new(ProcessOutputChannel {
            sender,
            failed: std::sync::atomic::AtomicBool::new(false),
            used: std::sync::atomic::AtomicBool::new(false),
        }));
        Ok(Self {
            channel: Some(channel),
            lifetime_writer: Some(lifetime_writer),
            child: Some(pid),
            registration,
        })
    }

    fn finish(&mut self, drain: OutputDrain) -> ProcessOutputFinish {
        let mut limit = OutputDrainLimit::new(drain, has_controlling_terminal);
        let drain = drain != OutputDrain::Discard;
        let channel_failed = self.channel.as_ref().is_some_and(|channel| {
            channel
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .failed
                .load(std::sync::atomic::Ordering::Acquire)
        });
        let mut finish_sent = false;
        if drain && !channel_failed {
            if let Some(channel) = &self.channel {
                loop {
                    match channel
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .sender
                        .send(&[OUTPUT_RELAY_FINISH])
                    {
                        Ok(1) => {
                            finish_sent = true;
                            break;
                        }
                        Ok(_) => break,
                        // The finish marker queues behind every record the
                        // caller just sent, so a burst that filled the relay
                        // socket makes this the send most likely to see
                        // backpressure. Treating Darwin's ENOBUFS as fatal
                        // here skipped the marker, and the watchdog then
                        // killed a healthy relay and reported OutputFailed.
                        Err(error) if output_relay_backpressure(&error) => {
                            if limit.expired() {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            }
        }
        self.channel.take();
        let Some(pid) = self.child.take() else {
            self.registration.take();
            return if channel_failed {
                ProcessOutputFinish::OutputFailed
            } else {
                ProcessOutputFinish::Complete
            };
        };
        let mut status = 0;
        if !drain || channel_failed || !finish_sent {
            // EOF is the portable parent-lifetime signal. The watchdog, not
            // this process, owns the possibly blocked relay and reaps it.
            self.lifetime_writer.take();
            limit.give_up_reader();
        }
        while !limit.expired() {
            let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if waited == pid {
                self.registration.take();
                return if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) == 125 {
                    ProcessOutputFinish::CleanupIncomplete
                } else if drain
                    && (!channel_failed && finish_sent && libc::WEXITSTATUS(status) == 0)
                {
                    ProcessOutputFinish::Complete
                } else if !drain && libc::WEXITSTATUS(status) == 1 {
                    // Exit 1 is the watchdog's successful forced-teardown
                    // report: it observed owner EOF, killed the blocked relay,
                    // and reaped it. Queued output was intentionally discarded.
                    ProcessOutputFinish::Complete
                } else {
                    ProcessOutputFinish::OutputFailed
                };
            }
            if waited < 0 {
                self.registration.take();
                return ProcessOutputFinish::CleanupIncomplete;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.lifetime_writer.take();
        let reaped = stop_output_relay_watchdog(pid, true);
        self.registration.take();
        // A relay child that never drains is usually blocked on an
        // undrained sink, not a leaked descendant: the watchdog kill above
        // reaps it, so only genuinely unreaped helpers fail closed. Lost
        // output preserves the command's own status instead of raising 125.
        if reaped {
            ProcessOutputFinish::OutputFailed
        } else {
            ProcessOutputFinish::CleanupIncomplete
        }
    }
}

impl Drop for ProcessOutputEndpoint {
    fn drop(&mut self) {
        self.channel.take();
        self.lifetime_writer.take();
        if let Some(pid) = self.child.take() {
            let _ = stop_output_relay_watchdog(pid, true);
        }
        self.registration.take();
    }
}

impl ProcessOutputRelay {
    /// Capture the exec-boundary descriptor bitmap and start a serialized
    /// primary stdout/stderr relay. Stderr also has an independent dormant
    /// fallback so a blocked stdout cannot suppress the bounded timeout or
    /// cancellation diagnostic that explains the terminal status. When no
    /// static capture ran (Windows and embedding links without the init
    /// sections; musl binaries capture through the `.init_array.00000`
    /// fallback), live descriptors are probed instead of failing.
    pub fn start() -> std::io::Result<Self> {
        use std::os::fd::AsRawFd as _;

        // Take the initializers' addresses so the linker keeps their objects
        // in every binary that starts a relay (see above).
        std::hint::black_box(&CAPTURE_ENTRY_STDIO);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        std::hint::black_box(&CAPTURE_ENTRY_STDIO_LATE);
        let stored_mask = ENTRY_STDIO_MASK.load(std::sync::atomic::Ordering::Relaxed);
        let entry_mask = resolve_entry_stdio_mask(stored_mask);
        let stdout = snapshot_process_output(
            libc::STDOUT_FILENO,
            entry_mask & (1 << libc::STDOUT_FILENO) != 0,
        )?;
        let stderr = snapshot_process_output(
            libc::STDERR_FILENO,
            entry_mask & (1 << libc::STDERR_FILENO) != 0,
        )?;
        let stdout_present = stdout.is_some();
        let stderr_present = stderr.is_some();
        let fallback_stderr = match stderr.as_ref() {
            Some(stderr) => snapshot_process_output(stderr.as_raw_fd(), true)?,
            None => None,
        };
        let primary = if stdout_present || stderr_present {
            Some(ProcessOutputEndpoint::start(stdout, stderr)?)
        } else {
            None
        };
        let stderr_fallback = match fallback_stderr {
            Some(stderr) => match ProcessOutputEndpoint::start(None, Some(stderr)) {
                Ok(endpoint) => Some(endpoint),
                Err(error) => {
                    drop(primary);
                    return Err(error);
                }
            },
            None => None,
        };
        let stdout_channel = primary
            .as_ref()
            .and_then(|endpoint| endpoint.channel.clone());
        let stderr_channel = stdout_channel.clone();
        let stderr_fallback_channel = stderr_fallback
            .as_ref()
            .and_then(|endpoint| endpoint.channel.clone());
        Ok(Self {
            primary,
            stderr_fallback,
            stdout_channel,
            stderr_channel,
            stderr_fallback_channel,
            stdout_present,
            stderr_present,
        })
    }

    /// Return the writer bound to stdout's entry-time open file description.
    pub fn stdout(&self) -> ProcessRelayWriter {
        ProcessRelayWriter {
            channel: self.stdout_channel.clone(),
            fallback: None,
            target: libc::STDOUT_FILENO as u8,
            present_at_entry: self.stdout_present,
            failed: false,
        }
    }

    /// Return the writer bound to stderr's entry-time open file description.
    pub fn stderr(&self) -> ProcessRelayWriter {
        ProcessRelayWriter {
            channel: self.stderr_channel.clone(),
            fallback: self.stderr_fallback_channel.clone(),
            target: libc::STDERR_FILENO as u8,
            present_at_entry: self.stderr_present,
            failed: false,
        }
    }

    /// Finish queued output; `drain` says how long an external sink may hold
    /// process termination.
    pub fn finish(mut self, drain: OutputDrain) -> ProcessOutputFinish {
        let fallback_used = self
            .stderr_fallback_channel
            .as_ref()
            .is_some_and(|channel| {
                channel
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .used
                    .load(std::sync::atomic::Ordering::Acquire)
            });
        self.stdout_channel.take();
        self.stderr_channel.take();
        self.stderr_fallback_channel.take();
        let primary_complete = self
            .primary
            .as_mut()
            .map_or(ProcessOutputFinish::Complete, |endpoint| {
                endpoint.finish(drain)
            });
        let fallback_complete =
            self.stderr_fallback
                .as_mut()
                .map_or(ProcessOutputFinish::Complete, |endpoint| {
                    endpoint.finish(if fallback_used {
                        drain
                    } else {
                        OutputDrain::Discard
                    })
                });
        match (primary_complete, fallback_complete) {
            (ProcessOutputFinish::CleanupIncomplete, _)
            | (_, ProcessOutputFinish::CleanupIncomplete) => ProcessOutputFinish::CleanupIncomplete,
            (ProcessOutputFinish::OutputFailed, _) | (_, ProcessOutputFinish::OutputFailed) => {
                ProcessOutputFinish::OutputFailed
            }
            (ProcessOutputFinish::Complete, ProcessOutputFinish::Complete) => {
                ProcessOutputFinish::Complete
            }
        }
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Start a child session before exec; all work in this post-fork closure is
/// async-signal-safe. No allocation or Rust runtime operation runs there.
pub(crate) fn isolate(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: setsid has no memory arguments and is safe between fork/exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

/// Per-thread launch barrier. A handled signal delivered to the spawning
/// thread remains pending until the child session has both exec'd and been
/// registered as owned. No process-global mutex is held meanwhile (where forks
/// exclude each other, [`ForkGate`] covers the fork alone), so parallel suite
/// launches remain concurrent.
struct BlockedLaunchSignals {
    previous: libc::sigset_t,
    active: bool,
}

impl BlockedLaunchSignals {
    fn install() -> std::io::Result<Self> {
        // SAFETY: both sets are initialized before use and pthread_sigmask
        // writes only the supplied previous-mask object.
        unsafe {
            let mut blocked: libc::sigset_t = std::mem::zeroed();
            let mut previous: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut blocked);
            for signal in HANDLED_SIGNALS {
                libc::sigaddset(&mut blocked, signal);
            }
            let error = libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut previous);
            if error != 0 {
                return Err(std::io::Error::from_raw_os_error(error));
            }
            Ok(Self {
                previous,
                active: true,
            })
        }
    }

    fn previous(&self) -> libc::sigset_t {
        // SAFETY: sigset_t is plain initialized C storage.
        unsafe { std::ptr::read(&self.previous) }
    }

    fn restore(&mut self) -> std::io::Result<()> {
        // SAFETY: `previous` was initialized by pthread_sigmask above.
        unsafe {
            if !self.active {
                return Ok(());
            }
            let error =
                libc::pthread_sigmask(libc::SIG_SETMASK, &self.previous, std::ptr::null_mut());
            if error != 0 {
                return Err(std::io::Error::from_raw_os_error(error));
            }
            self.active = false;
            Ok(())
        }
    }

    fn keep_blocked(mut self) {
        self.active = false;
    }
}

impl Drop for BlockedLaunchSignals {
    fn drop(&mut self) {
        // SAFETY: restoring a saved mask is always valid. Drop cannot surface
        // an error, but explicit successful launches use `restore` above.
        unsafe {
            if self.active {
                libc::pthread_sigmask(libc::SIG_SETMASK, &self.previous, std::ptr::null_mut());
                self.active = false;
            }
        }
    }
}

/// Restore default cancellation dispositions in a forked child while those
/// signals are still blocked. This prevents a pending child-directed signal
/// from running Dot's inherited capture handler and then disappearing at exec.
unsafe fn reset_child_signal_dispositions() -> std::io::Result<()> {
    for signal in HANDLED_SIGNALS {
        // SAFETY: zero initialization is valid for sigaction and every pointer
        // passed to libc names initialized local storage.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = libc::SIG_DFL;
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    // Preserve the caller's exec-visible SIGCHLD policy for the actual target
    // while internal supervisor/helper children always run with SIG_DFL.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = if TARGET_SIGCHLD_IGNORED.load(std::sync::atomic::Ordering::SeqCst) {
        libc::SIG_IGN
    } else {
        libc::SIG_DFL
    };
    action.sa_flags = TARGET_SIGCHLD_FLAGS.load(std::sync::atomic::Ordering::SeqCst);
    unsafe { libc::sigemptyset(&mut action.sa_mask) };
    if unsafe { libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Adopt orphaned suite descendants so their lifecycle never depends on an
/// outer init process reaping promptly. Other Unix platforms reap through
/// their init process because Linux's subreaper facility is not available.
pub(crate) fn adopt_descendants() -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // SAFETY: prctl has no pointer arguments for PR_SET_CHILD_SUBREAPER.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Observe a child's exit without releasing its PID/session identity. A
/// retained zombie leader prevents reuse throughout descendant teardown.
/// Transient `waitid` pressure on Darwin (proc-table contention under
/// fork storms surfaces `EAGAIN`); bounded so a persistently broken
/// query still fails instead of spinning the supervisor forever.
const WAITID_EAGAIN_RETRIES: u32 = 100;

/// Whether a `waitid` failure is transient pressure worth polling again.
/// A missed tick only delays exit detection by a millisecond; every
/// caller treats `Ok(false)` as "not observed exited yet" and repolls.
fn waitid_retryable(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::EAGAIN)
}

pub(crate) fn exited(child: &Child) -> std::io::Result<bool> {
    // SAFETY: siginfo is initialized; waitid writes only this local value.
    let mut eagain_retries = 0;
    loop {
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) != 0
            {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(false);
                }
                if waitid_retryable(&error) && eagain_retries < WAITID_EAGAIN_RETRIES {
                    eagain_retries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                return Err(error);
            }
            // Filter the event as well as its identity: a stop or continuation
            // must never authorize reaping a retained foreground job.
            return Ok(info.si_pid() != 0
                && matches!(
                    info.si_code,
                    libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
                ));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProcessInfo {
    pid: u32,
    parent: u32,
    group: u32,
    session: u32,
    live: bool,
    identity: ProcessIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ProcessIdentity {
    pid: u32,
    /// Linux and Android expose the kernel start tick in procfs. Portable
    /// snapshots intentionally leave this absent because they never authorize
    /// a process-directed signal or wait from a numeric PID.
    start: Option<u64>,
}

/// The processes of one session, as [`process_snapshot`] would report them.
///
/// Reading every stat file is most of the CPU time of an update on a host with
/// thousands of processes, and the check after each supervised command wants
/// one session only. `getsid` answers that for a small part of the cost.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn session_snapshot(session: u32, deadline: Instant) -> Option<Vec<ProcessInfo>> {
    #[cfg(test)]
    let force_portable = FORCE_PROC_SNAPSHOT_UNAVAILABLE.load(std::sync::atomic::Ordering::SeqCst);
    #[cfg(not(test))]
    let force_portable = false;
    let rows = if force_portable {
        None
    } else {
        proc_process_rows(Path::new("/proc"), deadline, |pid| {
            in_another_session(pid, session)
        })
    };
    #[cfg(test)]
    if rows.is_some() {
        GLOBAL_PROCESS_SNAPSHOT_CALLS.with(|calls| calls.set(calls.get() + 1));
    }
    let mut members = rows.or_else(|| process_snapshot(deadline))?;
    members.retain(|process| process.session == session);
    Some(members)
}

/// Whether `pid` is known to be outside `session`.
///
/// The answer holds for the rest of the walk: a process can leave its session
/// (`setsid`) but never join one that exists, and its children start in its
/// own. Session 0 is one that this PID namespace cannot name, as for kernel
/// threads, or a process that is already being released. An error leaves the
/// decision to the stat file.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn in_another_session(pid: u32, session: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: getsid takes a PID and no pointers.
    let found = unsafe { libc::getsid(raw) };
    found >= 0 && found as u32 != session
}

/// Snapshot all live processes once per polling pass, so a busy first session
/// cannot consume the discovery budget allocated to later workers.
fn process_snapshot(deadline: Instant) -> Option<Vec<ProcessInfo>> {
    #[cfg(test)]
    GLOBAL_PROCESS_SNAPSHOT_CALLS.with(|calls| calls.set(calls.get() + 1));
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        #[cfg(test)]
        let force_portable =
            FORCE_PROC_SNAPSHOT_UNAVAILABLE.load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let force_portable = false;
        if !force_portable {
            if let Some(processes) = proc_process_snapshot(Path::new("/proc"), deadline) {
                return Some(processes);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(processes) = macos_native_snapshot(deadline) {
            return Some(processes);
        }
    }
    // This is an OS process-table interface, not a caller-selected tool.
    #[cfg(target_os = "android")]
    let mut command = Command::new("/system/bin/ps");
    #[cfg(not(target_os = "android"))]
    let mut command = Command::new("/bin/ps");
    // macOS ps rejects the Linux group/session keywords: it prints the
    // columns it knows and exits nonzero, so request only the portable
    // columns there and resolve group/session per PID below.
    #[cfg(target_os = "macos")]
    command.args(["-A", "-o", "pid=,ppid=,stat="]);
    #[cfg(not(target_os = "macos"))]
    command.args(["-A", "-o", "pid=,ppid=,pgid=,sid=,stat="]);
    let bytes = snapshot(command, deadline)?;
    #[cfg(target_os = "macos")]
    let processes = parse_macos_ps_snapshot(&bytes)?;
    #[cfg(not(target_os = "macos"))]
    let processes = parse_ps_snapshot(&bytes)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // `ps` supplies an atomic topology row but no start generation. Read
        // each still-present row back through procfs before granting any
        // process-directed authority; the internal `ps` helper has already
        // been reaped and is therefore skipped rather than misattributed.
        let mut validated = Vec::with_capacity(processes.len());
        for observed in processes {
            #[cfg(test)]
            if FORCE_FALLBACK_PROCESS_INFO_UNAVAILABLE.load(std::sync::atomic::Ordering::SeqCst) {
                return None;
            }
            match linux_process_info_result(observed.pid) {
                Ok(Some(current)) => validated.push(current),
                // A process that vanished after its complete ps row is
                // unrelated churn, not a partial snapshot.
                Ok(None) => {}
                // Permission, parse, and other query failures leave a listed
                // identity unaccounted for and invalidate the whole pass.
                Err(_) => return None,
            }
        }
        Some(validated)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    Some(processes)
}

/// Resolve the group/session pair for one macOS `ps` row.
///
/// The supervisor deliberately keeps the leader unreaped until the empty
/// proof completes, so every macOS observation races a zombie leader:
/// Darwin answers ESRCH for getpgid/getsid once the process has exited
/// even though `ps` still lists it. A zombie (`Z...` state) therefore
/// keeps its row with a self-referential pair: the row is definitively
/// dead, so the pair preserves the leader-observed proof without
/// authorizing delivery to any live group (delivery, survivor checks,
/// and direct-authority escalation only consult live rows). A
/// non-zombie row that vanished between the listing and the query is
/// unrelated churn (`Ok(None)`); any other query failure fails the
/// whole snapshot closed (`Err`).
#[cfg(any(test, target_os = "macos"))]
fn macos_row_membership(pid: u32, zombie: bool) -> std::io::Result<Option<(u32, u32)>> {
    // SAFETY: getpgid/getsid take a PID and no pointers.
    let group = unsafe { libc::getpgid(pid as libc::pid_t) };
    let group_errno = if group < 0 {
        std::io::Error::last_os_error().raw_os_error()
    } else {
        None
    };
    let session = unsafe { libc::getsid(pid as libc::pid_t) };
    let session_errno = if session < 0 {
        std::io::Error::last_os_error().raw_os_error()
    } else {
        None
    };
    match (group_errno, session_errno) {
        (None, None) => Ok(Some((group as u32, session as u32))),
        _ if group_errno.is_none_or(|errno| errno == libc::ESRCH)
            && session_errno.is_none_or(|errno| errno == libc::ESRCH) =>
        {
            if zombie {
                Ok(Some((pid, pid)))
            } else {
                Ok(None)
            }
        }
        _ => Err(std::io::Error::other("macOS session query failed")),
    }
}

/// Snapshot the macOS process table without spawning `ps`.
///
/// A fork+exec costs ~200ms on loaded macOS runners and teardown takes
/// several snapshots per stop, so spawn latency burns the verification
/// budget and reports "could not verify". `proc_listpids` enumerates the
/// table in one syscall and each row resolves through `proc_pidinfo` plus
/// `getsid`, matching the `ps` fallback row-for-row. Any failure returns
/// None and the caller falls back to `ps`.
#[cfg(target_os = "macos")]
fn macos_native_snapshot(deadline: Instant) -> Option<Vec<ProcessInfo>> {
    // `PROC_ALL_PIDS` is stable libproc ABI (1) but absent from libc 0.2.
    const PROC_ALL_PIDS: u32 = 1;
    let mut capacity: usize = 4096;
    let mut pids: Vec<i32> = Vec::new();
    let mut complete = false;
    // Check the deadline once (see proc_process_snapshot): never start
    // past-due work, but never abandon the fetch loop in flight.
    if Instant::now() >= deadline {
        return None;
    }
    // A full buffer may mean truncation (processes fork concurrently), so
    // grow boundedly until a fetch leaves room, then fall back to `ps`.
    for _ in 0..4 {
        pids.resize(capacity, 0);
        // SAFETY: pids owns capacity pid_t slots; PROC_ALL_PIDS lists all.
        let written = unsafe {
            libc::proc_listpids(
                PROC_ALL_PIDS,
                0,
                pids.as_mut_ptr().cast(),
                (capacity * std::mem::size_of::<i32>()) as libc::c_int,
            )
        };
        if written < 0 {
            return None;
        }
        let count = (written as usize) / std::mem::size_of::<i32>();
        if count < capacity {
            pids.truncate(count);
            complete = true;
            break;
        }
        capacity = capacity.saturating_mul(2);
    }
    if !complete {
        return None;
    }
    let mut processes = Vec::with_capacity(pids.len());
    for pid in pids {
        let Ok(pid) = u32::try_from(pid) else {
            continue;
        };
        // PID 0 (the kernel scheduler) is skipped: querying it would
        // alias the caller.
        if pid == 0 {
            continue;
        }
        match macos_native_process_info(pid) {
            Ok(Some(process)) => processes.push(process),
            Ok(None) => {}
            Err(()) => return None,
        }
    }
    Some(processes)
}

/// Resolve one macOS snapshot row through `proc_pidinfo`.
///
/// Returns `Ok(None)` for a row that exited mid-query (unrelated churn),
/// `Err` for any other query failure (fails the whole snapshot closed,
/// matching the `ps` fallback), and the row otherwise. The `getsid`
/// lookup is bracketed with two matching kernel records so PID reuse or
/// a concurrent setsid cannot splice topology from different generations
/// into one row. Zombies keep the self-referential pair the `ps`
/// fallback uses since they are definitively dead; an unreadable zombie
/// reports parent zero (unknown) since only its presence is observable.
#[cfg(target_os = "macos")]
fn macos_native_process_info(pid: u32) -> std::result::Result<Option<ProcessInfo>, ()> {
    let before = match macos_bsd_info(pid) {
        Ok(BsdOutcome::Record(info)) => info,
        Ok(BsdOutcome::Gone) => return Ok(None),
        Ok(BsdOutcome::Zombie) => {
            return Ok(Some(ProcessInfo {
                pid,
                parent: 0,
                group: pid,
                session: pid,
                live: false,
                identity: ProcessIdentity { pid, start: None },
            }));
        }
        Err(()) => return Err(()),
    };
    if before.pbi_status == libc::SZOMB {
        return Ok(Some(ProcessInfo {
            pid,
            parent: before.pbi_ppid,
            group: pid,
            session: pid,
            live: false,
            identity: ProcessIdentity { pid, start: None },
        }));
    }
    // SAFETY: getsid takes a PID and no pointers.
    let session = unsafe { libc::getsid(pid as libc::pid_t) };
    if session < 0 {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        return Err(());
    }
    let after = match macos_bsd_info(pid) {
        Ok(BsdOutcome::Record(info)) => info,
        // The row died between the two records: report the zombie with
        // the parent observed while it was still readable.
        Ok(BsdOutcome::Gone) | Ok(BsdOutcome::Zombie) => {
            return Ok(Some(ProcessInfo {
                pid,
                parent: before.pbi_ppid,
                group: pid,
                session: pid,
                live: false,
                identity: ProcessIdentity { pid, start: None },
            }));
        }
        Err(()) => return Err(()),
    };
    // A generation change between the two records means the PID was
    // reused mid-query; skip the row rather than splicing generations.
    // Liveness (live versus zombie) is compared but the scheduling
    // status is not: a busy writer flaps between running and sleeping
    // across two back-to-back reads, which would drop live rows
    // (notably the provider during teardown), while a row that died
    // mid-query must never report as live.
    let before_live = before.pbi_status != libc::SZOMB;
    let after_live = after.pbi_status != libc::SZOMB;
    if before.pbi_pid != after.pbi_pid
        || before_live != after_live
        || before.pbi_ppid != after.pbi_ppid
        || before.pbi_pgid != after.pbi_pgid
        || before.pbi_start_tvsec != after.pbi_start_tvsec
        || before.pbi_start_tvusec != after.pbi_start_tvusec
    {
        return Ok(None);
    }
    Ok(Some(ProcessInfo {
        pid,
        parent: before.pbi_ppid,
        group: before.pbi_pgid,
        session: session as u32,
        live: true,
        identity: ProcessIdentity { pid, start: None },
    }))
}

/// Outcome of one macOS process-record query.
#[cfg(target_os = "macos")]
enum BsdOutcome {
    /// A complete record for the requested PID.
    Record(libc::proc_bsdinfo),
    /// The PID is gone, reused, or unobservable: unrelated churn.
    Gone,
    /// The PID exists but `proc_pidinfo` cannot read it: an unreaped
    /// zombie, which the teardown proof must observe as present-but-dead.
    Zombie,
}

/// Read one macOS process record through `proc_pidinfo`.
///
/// `proc_pidinfo` cannot read zombies, so an `ESRCH` row is probed with
/// `kill(pid, 0)`: a present-but-unreadable PID is reported as a zombie
/// (matching the `ps` fallback, which lists zombies) while a fully gone
/// PID is churn. The probe re-reads once so an exit/refork race resolves
/// to the fresh live record instead of a zombie row for a live process.
/// Permission-denied rows stay skipped without probing: session members
/// are always same-user observable, so skipping cannot hide a member.
/// Any other query failure fails closed like the `ps` fallback.
#[cfg(target_os = "macos")]
fn macos_bsd_info(pid: u32) -> std::result::Result<BsdOutcome, ()> {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return Err(());
    };
    let Ok(size) = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()) else {
        return Err(());
    };
    match macos_bsd_read(pid, pid_i32, size) {
        Ok(info) => Ok(BsdOutcome::Record(info)),
        Err(error) if error == libc::ESRCH => {
            // SAFETY: positive PID and signal zero only probe existence.
            if unsafe { libc::kill(pid_i32, 0) } != 0 {
                return Ok(BsdOutcome::Gone);
            }
            match macos_bsd_read(pid, pid_i32, size) {
                Ok(info) => Ok(BsdOutcome::Record(info)),
                Err(error) if error == libc::ESRCH => Ok(BsdOutcome::Zombie),
                Err(error) if error == libc::EPERM || error == libc::EACCES => Ok(BsdOutcome::Gone),
                Err(_) => Err(()),
            }
        }
        Err(error) if error == libc::EPERM || error == libc::EACCES => Ok(BsdOutcome::Gone),
        Err(_) => Err(()),
    }
}

/// One `proc_pidinfo` attempt: a complete matching record, or the errno.
///
/// A complete record for another PID reports `ESRCH`: the slot was
/// reused mid-query, which the caller treats like an exited row.
#[cfg(target_os = "macos")]
fn macos_bsd_read(
    pid: u32,
    pid_i32: i32,
    size: i32,
) -> std::result::Result<libc::proc_bsdinfo, i32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    // SAFETY: info owns size writable bytes and this flavor has no
    // auxiliary argument.
    let written = unsafe {
        libc::proc_pidinfo(
            pid_i32,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        )
    };
    if written == size && info.pbi_pid == pid {
        return Ok(info);
    }
    if written == size {
        return Err(libc::ESRCH);
    }
    Err(std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL))
}

/// Parse the macOS `ps` columns and resolve group/session per PID.
///
/// macOS `ps` has no numeric session/group keywords, so the snapshot
/// requests only PID/PPID/state and reads the rest through getpgid/getsid.
/// A PID that exits between the listing and the query is unrelated churn;
/// any other query failure fails the whole snapshot closed. PID 0 (the
/// kernel scheduler) is skipped: querying it would alias the caller.
#[cfg(target_os = "macos")]
fn parse_macos_ps_snapshot(bytes: &[u8]) -> Option<Vec<ProcessInfo>> {
    let mut processes = Vec::new();
    for bytes in bytes.split(|byte| *byte == b'\n') {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line = std::str::from_utf8(bytes).ok()?;
        let mut fields = line.split_whitespace();
        let pid = fields.next()?.parse::<u32>().ok()?;
        let parent = fields.next()?.parse::<u32>().ok()?;
        let state = fields.next()?;
        if fields.next().is_some() {
            return None;
        }
        if pid == 0 {
            continue;
        }
        let (group, session) = match macos_row_membership(pid, state.starts_with('Z')) {
            Ok(Some(pair)) => pair,
            Ok(None) => continue,
            Err(_) => return None,
        };
        processes.push(ProcessInfo {
            pid,
            parent,
            group,
            session,
            live: !state.starts_with('Z'),
            identity: ProcessIdentity { pid, start: None },
        });
    }
    Some(processes)
}

// The macOS snapshot path uses `parse_macos_ps_snapshot`; keep this parser
// for unit tests on every platform so malformed-row coverage still builds.
#[cfg(any(test, not(target_os = "macos")))]
fn parse_ps_snapshot(bytes: &[u8]) -> Option<Vec<ProcessInfo>> {
    let mut processes = Vec::new();
    for bytes in bytes.split(|byte| *byte == b'\n') {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line = std::str::from_utf8(bytes).ok()?;
        let mut fields = line.split_whitespace();
        let pid = fields.next()?.parse::<u32>().ok()?;
        let parent = fields.next()?;
        let group = fields.next()?;
        let session = fields.next()?;
        let state = fields.next()?;
        if fields.next().is_some() {
            return None;
        }
        // An exited row is churn: a fully-dead (`X`) row, or a row reaped
        // mid-read that keeps its last state beside procfs's `0 -1 -1`
        // placeholder (see `proc_stat_exited`). Neither parses as live
        // topology, so skip it like a vanished entry instead of failing the
        // snapshot. (busybox `ps` prints the placeholder unsigned, which the
        // procfs re-validation below catches instead.)
        if state.starts_with('X') || (parent, group, session) == ("0", "-1", "-1") {
            continue;
        }
        let parent = parent.parse::<u32>().ok()?;
        let group = group.parse::<u32>().ok()?;
        let session = session.parse::<u32>().ok()?;
        processes.push(ProcessInfo {
            pid,
            parent,
            group,
            session,
            live: !state.starts_with('Z'),
            identity: ProcessIdentity { pid, start: None },
        });
    }
    Some(processes)
}

/// Whether a procfs query failed because the process is already gone. A
/// numeric entry can exit between directory listing and stat read: ENOENT
/// means it was gone before open, ESRCH means it exited (and was reaped)
/// between open and read. Both are unrelated churn, not a partial view;
/// anything else stays fail-closed.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn proc_process_vanished(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

/// Whether an unreadable procfs entry belongs to another app.
///
/// Android denies an app's reads of other apps' stat files, and app
/// processes cannot change UID (no setuid), so a permission-denied entry
/// is provably foreign to every owned session. Linux keeps denials
/// fail-closed instead: a setuid descendant's stat stays world-readable
/// there, so an unreadable stat indicates a genuinely partial view.
#[cfg(any(test, target_os = "android"))]
fn proc_process_foreign(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
static FORCE_FAKE_PROC_STAT_ESRCH_ROOT: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

/// Exact stat path that must fail with permission denied. Mode-bit tricks
/// cannot simulate EACCES for root, so the seam injects the errno directly;
/// registration is path-exact so parallel tests never observe it.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
static FORCE_FAKE_PROC_STAT_DENIED: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

/// Registered test fault for one fake stat path. The seams inject an exit
/// race (ESRCH) or a foreign-app denial (EACCES) only for registered fake
/// paths, so parallel tests using their own roots or the live process table
/// never observe them.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
fn injected_proc_stat_error(path: &Path) -> Option<std::io::Error> {
    if path.starts_with("/proc") {
        return None;
    }
    if FORCE_FAKE_PROC_STAT_DENIED
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .is_some_and(|denied| path == denied)
    {
        return Some(std::io::Error::from_raw_os_error(libc::EACCES));
    }
    if FORCE_FAKE_PROC_STAT_ESRCH_ROOT
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .is_some_and(|root| path.starts_with(root))
    {
        return Some(std::io::Error::from_raw_os_error(libc::ESRCH));
    }
    None
}

/// Read one procfs stat file.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn read_proc_stat(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut stat = Vec::new();
    read_proc_stat_into(path, &mut stat)?;
    Ok(stat)
}

/// Read one procfs stat file into a caller-owned buffer, replacing its
/// contents. Reusing the buffer keeps a table walk off the allocator; the
/// path itself converts through std's on-stack C-string buffer.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn read_proc_stat_into(path: &Path, stat: &mut Vec<u8>) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(error) = injected_proc_stat_error(path) {
        return Err(error);
    }
    stat.clear();
    File::open(path)?.read_to_end(stat).map(|_| ())
}

/// Allocation-free directory listing over raw `getdents64` records.
///
/// `std::fs::ReadDir` allocates an owned name for every entry. A host-wide
/// table walk visits every process, and parallel supervisors (one per
/// concurrent hook) each walk the table on completion; with the static musl
/// allocator's global lock, per-entry allocation turned those concurrent
/// walks into a lock convoy whose cost grew with both the host process count
/// and the number of parallel sessions. One reusable record buffer keeps the
/// walk entirely off the allocator.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct DirentWalk {
    directory: File,
    records: Vec<u8>,
    len: usize,
    offset: usize,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl DirentWalk {
    /// Fixed `linux_dirent64` header: inode (8), offset (8), record length
    /// (2), and type (1) precede the NUL-terminated name.
    const NAME_OFFSET: usize = 19;

    fn open(root: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;

        // Match `opendir`: a non-directory root fails at open instead of
        // blocking (a FIFO) or reaching the record parser.
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(root)?;
        Ok(Self {
            directory,
            records: vec![0; 32 * 1024],
            len: 0,
            offset: 0,
        })
    }

    /// Next entry name, `Ok(None)` at the end of the directory. Any read or
    /// record-format error reports an incomplete walk.
    fn next_name(&mut self) -> std::io::Result<Option<&[u8]>> {
        use std::os::fd::AsRawFd as _;

        while self.offset >= self.len {
            // SAFETY: the descriptor is owned by `self.directory`, and the
            // kernel writes at most `records.len()` bytes into the buffer.
            let read = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    self.directory.as_raw_fd(),
                    self.records.as_mut_ptr(),
                    self.records.len(),
                )
            };
            if read < 0 {
                let error = std::io::Error::last_os_error();
                // An interrupted call transferred nothing and left the
                // directory offset unchanged, so retrying cannot skip rows.
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if read == 0 {
                return Ok(None);
            }
            self.len = usize::try_from(read).map_err(|_| std::io::Error::other("getdents64"))?;
            self.offset = 0;
        }
        let start = self.offset;
        let record = &self.records[start..self.len];
        let malformed = || std::io::Error::new(std::io::ErrorKind::InvalidData, "dirent record");
        if record.len() <= Self::NAME_OFFSET {
            return Err(malformed());
        }
        let reclen = usize::from(u16::from_ne_bytes([record[16], record[17]]));
        if reclen <= Self::NAME_OFFSET || reclen > record.len() {
            return Err(malformed());
        }
        let name = &record[Self::NAME_OFFSET..reclen];
        let name_len = name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(name.len());
        self.offset = start + reclen;
        Ok(Some(
            &self.records[start + Self::NAME_OFFSET..start + Self::NAME_OFFSET + name_len],
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn proc_process_snapshot(root: &Path, deadline: Instant) -> Option<Vec<ProcessInfo>> {
    proc_process_rows(root, deadline, |_| false)
}

/// The rows of a procfs process table, without the PIDs that `foreign`
/// rules out before their stat file is read.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn proc_process_rows(
    root: &Path,
    deadline: Instant,
    foreign: impl Fn(u32) -> bool,
) -> Option<Vec<ProcessInfo>> {
    use std::os::unix::ffi::OsStrExt as _;

    // Check the deadline once: never start past-due work, but never
    // abandon a walk in flight. A thread starved mid-walk would
    // otherwise discard a completable snapshot and report None,
    // blinding every observer until the next round; callers' loops
    // are already deadline-gated, so a complete late snapshot is
    // strictly more useful than a refusal.
    if Instant::now() >= deadline {
        return None;
    }
    let mut entries = match DirentWalk::open(root) {
        Ok(entries) => entries,
        Err(_) => return None,
    };
    // The stat path and contents are rebuilt in place for every entry, so
    // the only per-walk allocations are these buffers and the result.
    let mut path = root.as_os_str().as_bytes().to_vec();
    path.push(b'/');
    let prefix = path.len();
    let mut stat = Vec::with_capacity(512);
    let mut processes = Vec::new();
    loop {
        // A listing error means the directory walk was incomplete. Falling
        // back to the fixed OS process-table command is safer than certifying
        // an empty session from a partial view.
        let name = match entries.next_name() {
            Ok(Some(name)) => name,
            Ok(None) => break,
            Err(_) => return None,
        };
        let Some(pid) = std::str::from_utf8(name)
            .ok()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if foreign(pid) {
            continue;
        }
        path.truncate(prefix);
        path.extend_from_slice(name);
        path.extend_from_slice(b"/stat");
        match read_proc_stat_into(Path::new(std::ffi::OsStr::from_bytes(&path)), &mut stat) {
            Ok(()) => {}
            Err(error) if proc_process_vanished(&error) => continue,
            // Android hides other apps' stat files behind permission errors;
            // those entries cannot be owned descendants, so skip them rather
            // than failing a snapshot that is complete for everything owned.
            #[cfg(target_os = "android")]
            Err(error) if proc_process_foreign(&error) => continue,
            Err(_) => return None,
        }
        // An exited row (fully dead, or reaped mid-read) is churn, not a
        // partial view: its placeholder topology never parses as live. Skip
        // it like a vanished entry — a dead process is definitively not a
        // live survivor the snapshot must report.
        if proc_stat_exited(&stat) {
            continue;
        }
        let info = parse_proc_process(pid, &stat)?;
        processes.push(info);
    }
    Some(processes)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
/// Post-comm fields of a procfs stat row: everything after the last `") "`
/// (comm itself may contain parens and spaces). `None` when the row has no
/// comm terminator — a short or corrupt read. Lazy, so table walks parse
/// each row without allocating.
fn proc_stat_fields(stat: &[u8]) -> Option<impl Iterator<Item = &[u8]>> {
    let end = stat.windows(2).rposition(|part| part == b") ")?;
    Some(
        stat[end + 2..]
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty()),
    )
}

/// Whether a procfs stat row describes a process that had already exited
/// when it was read: exited churn, never a live survivor. Shares the comm
/// scan with [`parse_proc_process`] so the two can never disagree about
/// where comm ends (comm may itself contain `") X "`).
///
/// A fully-dead (`X`, or `x` on older kernels) row is one case. The other
/// is a task reaped while its row was being formatted: the kernel samples
/// the state letter first and fills in ppid, pgrp, and session only while
/// the task still has signal state, so the row keeps its last state
/// (usually `Z`) beside the placeholder triple `0 -1 -1`. A task that
/// still has signal state always reports a real (non-negative) session, so
/// the triple proves the task was released. That is the process exiting,
/// except for exec from a non-leader thread, which releases the old leader
/// while the PID lives on; that microsecond window is the same one the
/// fully-dead `X` skip has always had, and the two-pass empty checks absorb
/// it.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn proc_stat_exited(stat: &[u8]) -> bool {
    let Some(mut fields) = proc_stat_fields(stat) else {
        return false;
    };
    if matches!(fields.next(), Some(b"X" | b"x")) {
        return true;
    }
    [fields.next(), fields.next(), fields.next()]
        == [Some(&b"0"[..]), Some(&b"-1"[..]), Some(&b"-1"[..])]
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn parse_proc_process(pid: u32, stat: &[u8]) -> Option<ProcessInfo> {
    fn number<T: std::str::FromStr>(field: Option<&[u8]>) -> Option<T> {
        std::str::from_utf8(field?).ok()?.parse().ok()
    }
    // Fields are consumed in order: state, ppid, pgrp, session, then the
    // start tick at index 19 (15 fields past the session).
    let mut fields = proc_stat_fields(stat)?;
    let state = fields.next()?;
    let parent = number(fields.next())?;
    let group = number(fields.next())?;
    let session = number(fields.next())?;
    let start = number::<u64>(fields.nth(15))?;
    Some(ProcessInfo {
        pid,
        parent,
        group,
        session,
        live: state != b"Z",
        identity: ProcessIdentity {
            pid,
            start: Some(start),
        },
    })
}

/// Parent of `pid` and a text that tells it from a later process with the
/// same number, read from the kernel without starting a program. `None` when
/// it is gone or cannot be read.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn parent_and_start(pid: u32) -> Option<(u32, String)> {
    let stat = read_proc_stat(Path::new(&format!("/proc/{pid}/stat"))).ok()?;
    let process = parse_proc_process(pid, &stat)?;
    Some((process.parent, process.identity.start?.to_string()))
}

/// See the Linux version.
#[cfg(target_os = "macos")]
pub(crate) fn parent_and_start(pid: u32) -> Option<(u32, String)> {
    match macos_bsd_info(pid) {
        Ok(BsdOutcome::Record(info)) => Some((
            info.pbi_ppid,
            format!("{}.{}", info.pbi_start_tvsec, info.pbi_start_tvusec),
        )),
        _ => None,
    }
}

/// Unknown on a platform without a cheap lookup.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
pub(crate) fn parent_and_start(_pid: u32) -> Option<(u32, String)> {
    None
}

#[cfg(any(target_os = "linux", target_os = "android"))]
enum PidFd {
    Open(std::os::fd::OwnedFd),
    Unsupported,
    Gone,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn stable_pidfd(state: PidFd) -> std::io::Result<Option<std::os::fd::OwnedFd>> {
    match state {
        PidFd::Open(pidfd) => Ok(Some(pidfd)),
        PidFd::Gone => Ok(None),
        PidFd::Unsupported => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "safe descendant delivery requires pidfd support",
        )),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_pidfd(pid: u32) -> std::io::Result<PidFd> {
    use std::os::fd::FromRawFd as _;

    #[cfg(test)]
    if FORCE_PIDFD_UNAVAILABLE.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(PidFd::Unsupported);
    }

    let Ok(pid) = i32::try_from(pid) else {
        return Ok(PidFd::Gone);
    };
    // SAFETY: pidfd_open takes a positive PID and flags=0. The returned
    // descriptor pins that exact identity across validation and delivery.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd >= 0 {
        // SAFETY: a successful syscall returns one newly owned descriptor.
        return Ok(PidFd::Open(unsafe {
            std::os::fd::OwnedFd::from_raw_fd(fd as i32)
        }));
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(PidFd::Gone),
        // Older kernels and Android sandboxes may not expose pidfds. Never
        // reopen the PID-reuse race with a raw process-directed fallback.
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EPERM) => Ok(PidFd::Unsupported),
        _ => Err(error),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn linux_process_info(pid: u32) -> Option<ProcessInfo> {
    linux_process_info_result(pid).ok().flatten()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn linux_process_info_result(pid: u32) -> std::io::Result<Option<ProcessInfo>> {
    let path = format!("/proc/{pid}/stat");
    let stat = match read_proc_stat(Path::new(&path)) {
        Ok(stat) => stat,
        Err(error) if proc_process_vanished(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    // An exited row (fully dead, or reaped mid-read) is churn, like a
    // vanished entry — never a live survivor to report.
    if proc_stat_exited(&stat) {
        return Ok(None);
    }
    parse_proc_process(pid, &stat)
        .map(Some)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid proc stat"))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[derive(Debug)]
enum BoundaryMatch {
    Matches,
    Delegated,
    ForeignMarker,
    Absent,
    Unknown,
    /// The candidate is part-way through `execve`: the kernel has installed
    /// its new address space but not yet recorded where the environment
    /// lives, so the environ reads back empty although the marker will be
    /// there once exec finishes. Its ownership is undecided, so the walk
    /// must not certify the session empty.
    Pending,
}

// Test seam: when set on this thread, `process_boundary` reads this fake
// procfs root instead of `/proc`, so ownership classification of a
// mid-exec candidate can be pinned without racing a real exec.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
thread_local! {
    static PROC_BOUNDARY_ROOT: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn process_boundary(pid: u32, expected: &str) -> BoundaryMatch {
    #[cfg(test)]
    if let Some(root) = PROC_BOUNDARY_ROOT.with(|root| root.borrow().clone()) {
        return process_boundary_in(&root, pid, expected);
    }
    process_boundary_in(Path::new("/proc"), pid, expected)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn process_boundary_in(root: &Path, pid: u32, expected: &str) -> BoundaryMatch {
    const MAX_ENVIRON_BYTES: u64 = 1024 * 1024;
    let process = root.join(pid.to_string());
    let Ok(file) = File::open(process.join("environ")) else {
        return BoundaryMatch::Unknown;
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_ENVIRON_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_ENVIRON_BYTES
    {
        return BoundaryMatch::Unknown;
    }
    let Some(tokens) = boundary_tokens(&bytes) else {
        // An empty environ is either a cleared environment or an exec still
        // in progress: the kernel answers an empty read until exec records
        // where the new environment lives, which comes after it has closed
        // close-on-exec descriptors (so the parent already saw the exec
        // succeed) and after it has loaded the program's interpreter (which
        // a cold page cache can stretch to tens of milliseconds). Only the
        // empty case pays the extra stat read.
        if bytes.is_empty() && environ_not_built(&process) {
            return BoundaryMatch::Pending;
        }
        return BoundaryMatch::Absent;
    };
    if let Some(index) = tokens
        .iter()
        .rposition(|token| token.as_slice() == expected.as_bytes())
    {
        if index + 1 == tokens.len() {
            BoundaryMatch::Matches
        } else {
            BoundaryMatch::Delegated
        }
    } else {
        BoundaryMatch::ForeignMarker
    }
}

/// Whether the process under `process` (a procfs PID directory) is alive
/// with an address space whose environment bounds are not set yet, which
/// happens between exec installing the new address space and exec laying
/// out argv and envp. Stat's `env_end` (field 51, Linux 3.5+) is still zero
/// then; a cleared environment instead reports `env_start == env_end` with
/// both nonzero.
///
/// - A task without an address space also reads an empty environ and
///   prints zero bounds (kernels before 6.14 let its environ open). It will
///   never finish an exec, so it is excluded: a zombie by state, and a task
///   still exiting by `PF_EXITING` in stat's flags (field 9), which exit
///   sets before it releases the address space. Releasing a large one can
///   take long enough that a stream of exiting children would otherwise
///   hold walks open. (Exec from a non-main thread kills the old main
///   thread first, which then looks the same; escapees are almost always
///   single-threaded, and the zombie that follows was never held either.)
/// - Exec sets both bounds to the same value just before it walks envp,
///   so a nonempty environment can briefly look cleared too, and an
///   environ read just before exec lays it out paired with a stat read
///   just after it does the same. Each can happen at most once per exec,
///   and the two-walk empty proof absorbs a single misread.
/// - A stat that is unreadable or too short (an older kernel) keeps the
///   previous classification.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn environ_not_built(process: &Path) -> bool {
    // Fields after comm start at field 3 (state, index 0), so field N is
    // at N - 3.
    const STATE_INDEX: usize = 0;
    const FLAGS_INDEX: usize = 9 - 3;
    const ENV_END_INDEX: usize = 51 - 3;
    // `PF_EXITING` from the kernel's sched.h; Android shares the value.
    const PF_EXITING: u64 = 0x4;
    let Ok(stat) = read_proc_stat(&process.join("stat")) else {
        return false;
    };
    let Some(fields) = proc_stat_fields(&stat).map(Iterator::collect::<Vec<_>>) else {
        return false;
    };
    let exiting = fields
        .get(FLAGS_INDEX)
        .and_then(|flags| std::str::from_utf8(flags).ok()?.parse::<u64>().ok())
        .map(|flags| flags & PF_EXITING != 0);
    !matches!(
        fields.get(STATE_INDEX).copied(),
        None | Some(b"Z" | b"X" | b"x")
    ) && exiting == Some(false)
        && fields
            .get(ENV_END_INDEX)
            .is_some_and(|env_end| *env_end == b"0")
}

/// Total time undecided mid-exec candidates (see `BoundaryMatch::Pending`)
/// may hold one teardown's walks open, counted from the first walk that
/// only a candidate kept from certifying, so an earlier candidate's hold
/// shortens a later one's. A normal exec leaves that state in well under a
/// millisecond, and a cold page cache on a loaded host was seen stretching
/// it past 70ms. Anything longer is a stuck exec, which escapes as it did
/// before Pending existed, or a stream of short-lived candidates that must
/// not be able to starve the empty proof until the deadline. It equals the
/// TERM grace by design: a hold should never outlast the time a cooperative
/// member gets to exit.
#[cfg(any(target_os = "linux", target_os = "android"))]
const PENDING_ADOPTION_GRACE: Duration =
    Duration::from_millis(GRACE_ATTEMPTS as u64 * GRACE_INTERVAL_MS);

/// Whether an undecided mid-exec direct child could be an escaped
/// descendant of the session led by `leader`. Session membership is only
/// ever inherited or newly created, never joined, and an owned leader
/// always starts its own session. So a child in this supervisor's own
/// session is one of the host's ordinary children, and a child in another
/// live owned session belongs to that session's teardown; neither may hold
/// this session's walks open. (A foreground child shares the host session,
/// so its mid-exec orphans keep the classification they had before Pending
/// existed.)
#[cfg(any(target_os = "linux", target_os = "android"))]
fn pending_candidate_may_be_ours(process: &ProcessInfo, leader: u32) -> bool {
    // SAFETY: getsid takes a PID (0 = this process) and no pointers.
    let host_session = unsafe { libc::getsid(0) };
    if u32::try_from(host_session).is_ok_and(|host| host == process.session) {
        return false;
    }
    process.session == leader || !is_registered_session_leader(process.session)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn boundary_tokens(environ: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut prefix = SESSION_BOUNDARY_ENV.as_bytes().to_vec();
    prefix.push(b'=');
    environ
        .split(|byte| *byte == 0)
        .find_map(|entry| entry.strip_prefix(prefix.as_slice()))
        .map(|value| {
            value
                .split(|byte| *byte == b':')
                .map(<[u8]>::to_vec)
                .collect()
        })
}

/// Whether a process currently holds our session lease socket open. Only
/// file descriptors inherited through this session's spawn tree can match:
/// an unrelated process cannot forge the lease inode, and a descriptor the
/// candidate closed before the scan reads as absent. Any inspection failure
/// (exited candidate, unreadable fd table) fails closed toward no claim;
/// the post-teardown lease-closure check remains the backstop for genuine
/// orphans, and claiming still revalidates identity through a pidfd.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn process_holds_session_lease(pid: u32, lease: u64) -> bool {
    match session_lease_copy(pid, lease) {
        None => false,
        // A child with an owner is no leftover. It is asked again after the copy
        // was found, because a program can start in between.
        Some(LeaseCopy::Stays) => {
            !is_registered_session_leader(pid) && !is_registered_status_child(pid)
        }
        Some(LeaseCopy::ClosesOnExec) => !child_may_be_starting(pid),
    }
}

/// A process's copy of a session lease.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaseCopy {
    /// It stays open in the programs that the process runs. Every process of the
    /// session has such a copy.
    Stays,
    /// It is closed there. A child has it that this process has forked while the
    /// session was being launched, until the child runs its program. It belongs
    /// to another launch, and a signal would end that one's program.
    ClosesOnExec,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn session_lease_copy(pid: u32, lease: u64) -> Option<LeaseCopy> {
    let dir = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    let needle = format!("socket:[{lease}]");
    let needle = std::ffi::OsStr::new(&needle);
    let mut found = None;
    for entry in dir.flatten() {
        if std::fs::read_link(entry.path()).is_ok_and(|target| target.as_os_str() == needle) {
            if !closes_on_exec(pid, &entry.file_name()) {
                return Some(LeaseCopy::Stays);
            }
            found = Some(LeaseCopy::ClosesOnExec);
        }
    }
    found
}

/// Whether a descriptor of a process is closed when that runs another program.
/// False if it cannot be read.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn closes_on_exec(pid: u32, descriptor: &std::ffi::OsStr) -> bool {
    let path = Path::new("/proc")
        .join(pid.to_string())
        .join("fdinfo")
        .join(descriptor);
    std::fs::read_to_string(path).is_ok_and(|info| {
        info.lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .and_then(|flags| i32::from_str_radix(flags.trim(), 8).ok())
            .is_some_and(|flags| flags & libc::O_CLOEXEC != 0)
    })
}

/// Whether a child of this process with a copy that closes on exec can be one that
/// this module launches: it still is this program, or it is registered.
///
/// The order matters: a launch ends after its child is registered, so a child
/// whose launch is not in progress any more is found in the registration.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn child_may_be_starting(pid: u32) -> bool {
    let launching = STATUS_CHILD_LAUNCHES.load(std::sync::atomic::Ordering::SeqCst) != 0;
    let is_this_program = || {
        let program = |process: &str| std::fs::read_link(format!("/proc/{process}/exe"));
        match (program(&pid.to_string()), program("self")) {
            (Ok(child), Ok(own)) => child == own,
            _ => true,
        }
    };
    is_registered_session_leader(pid)
        || is_registered_status_child(pid)
        || (launching && is_this_program())
}

/// Whether a child that is still being started has a copy of a session lease.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn starting_child_holds_lease(lease: u64) -> bool {
    let own = std::process::id();
    process_snapshot(completion_snapshot_deadline()).is_some_and(|processes| {
        processes.iter().any(|process| {
            process.parent == own
                && process.live
                && session_lease_copy(process.pid, lease) == Some(LeaseCopy::ClosesOnExec)
                && child_may_be_starting(process.pid)
        })
    })
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn starting_child_holds_lease(_lease: u64) -> bool {
    false
}

/// How long the end of a session waits for programs that are being started and
/// have a copy of its lease until then.
const STARTING_CHILD_GRACE: Duration = Duration::from_secs(10);

#[cfg(any(target_os = "linux", target_os = "android"))]
struct OwnedMember {
    process: ProcessInfo,
    pidfd: std::os::fd::OwnedFd,
    signaled: bool,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl OwnedMember {
    fn claim(observed: &ProcessInfo) -> std::io::Result<Option<Self>> {
        let Some(pidfd) = stable_pidfd(open_pidfd(observed.pid)?)? else {
            return Ok(None);
        };
        // Read the identity again only after the pidfd exists. If the numeric
        // PID changed owners around open, either the start token or session no
        // longer matches and the pinned process is rejected without action.
        let Some(current) = linux_process_info(observed.pid) else {
            return Ok(None);
        };
        if current.identity != observed.identity || current.identity.start.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            process: current,
            pidfd,
            signaled: false,
        }))
    }

    fn refresh(&mut self, observed: &ProcessInfo) {
        if self.process.identity == observed.identity {
            self.process = observed.clone();
        }
    }

    fn refresh_from_kernel(&mut self) {
        match linux_process_info(self.process.pid) {
            Some(current) if current.identity == self.process.identity => {
                self.process = current;
            }
            Some(_) => self.process.live = false,
            None => {
                // A failed procfs read is not proof of exit. The retained
                // pidfd can distinguish a gone identity from an unreadable
                // live (or zombie) one without reopening PID reuse.
                self.process.live = !matches!(self.signal(0), Ok(false));
            }
        }
    }

    fn signal(&self, signal: i32) -> std::io::Result<bool> {
        use std::os::fd::AsRawFd as _;

        // SAFETY: the owned pidfd remains live for the syscall, siginfo is
        // null for ordinary delivery, and flags must be zero.
        if unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        } == 0
        {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(error)
        }
    }
}

/// Capture a portable process snapshot without a blocking pipe reader thread.
fn snapshot(mut command: Command, deadline: Instant) -> Option<Vec<u8>> {
    if Instant::now() >= deadline {
        return None;
    }
    // No per-iteration "entry with..." print: the sudo-PTY test's helper
    // writes to a small macOS PTY buffer nobody drains, so hot-path
    // diagnostics flow-control the helper into a 15s timeout (Heisenbug).
    let (reader, writer) = match internal_stream_pair() {
        Ok(pair) => pair,
        Err(_) => return None,
    };
    if reader.set_nonblocking(true).is_err() {
        return None;
    }
    // The fallback helper participates in the same launch generation as
    // every other status-owning child.  A concurrent adopted-zombie reaper
    // must never mistake the just-forked `ps` process for an unregistered
    // descendant and steal its wait status.
    let launch = StatusChildLaunch::begin();
    let fork_registration = STATUS_CHILD_FORK_REGISTRATION
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let pass = match MARKS_LATE.then(|| FORK_GATE.enter_until(deadline)) {
        Some(None) => return None,
        pass => pass.flatten(),
    };
    let mut child = match command
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return None,
    };
    drop(pass);
    let _registration = StatusChildRegistration::new(child.id());
    drop(fork_registration);
    drop(launch);
    // Command retains configured descriptors after spawn; release our writer
    // so child EOF is observable instead of timing out every valid snapshot.
    drop(command);
    let mut bytes = Vec::new();
    let mut reader = reader;
    use std::io::Read as _;
    loop {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = wait_child_until(&mut child, cleanup_deadline());
            return None;
        }
        let mut chunk = [0; 8192];
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                // No per-iteration "first byte" print: see the PTY
                // flow-control note at this function's entry.
                bytes.extend_from_slice(&chunk[..count]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = wait_child_until(&mut child, cleanup_deadline());
                return None;
            }
        }
    }
    // EOF is independent of process exit: a helper may close stdout early.
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Some(bytes),
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = wait_child_until(&mut child, cleanup_deadline());
                return None;
            }
        }
    }
}

/// Stop all still-owned session members, including descendants that created
/// another process group. Keep the leader unreaped until the final signal.
pub(crate) fn stop_session(
    child: &mut Child,
    first_signal: i32,
) -> std::io::Result<std::process::ExitStatus> {
    let mut tick = || Ok(());
    stop_session_with_tick(child, first_signal, &mut tick)
}

fn stop_session_with_tick(
    child: &mut Child,
    first_signal: i32,
    tick: &mut dyn FnMut() -> std::io::Result<()>,
) -> std::io::Result<std::process::ExitStatus> {
    stop_session_outcome(child, first_signal, tick).into_result()
}

fn stop_session_outcome(
    child: &mut Child,
    first_signal: i32,
    tick: &mut dyn FnMut() -> std::io::Result<()>,
) -> StopOutcome {
    let (mut statuses, tick_result) =
        stop_sessions_with_tick(std::slice::from_mut(child), first_signal, tick);
    StopOutcome {
        status: statuses.pop().expect("one owned child"),
        tick_error: tick_result.err(),
    }
}

/// How normal completion treats descendants that outlive the leader.
///
/// `Strict` verifies every descendant stopped and was reaped, escalating
/// through termination and full discovery; it is the default for arbitrary
/// commands (hooks, provider shims, test workers) whose survivors must be
/// stopped synchronously. `Detach` instead returns the leader's status as
/// soon as the leader exits and output is complete, leaving live
/// fire-and-forget holders running detached (they self-exit; later
/// sessions opportunistically reap them). Detach may therefore return
/// while grandchildren are still running — callers must not assume a
/// quiescent process table afterwards. Detach applies only to pinned
/// deterministic leaf tools (Git builtins) whose lingering children are
/// short telemetry and probe helpers by construction; cancellation,
/// timeouts, and unproven completion always take the strict path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LingerPolicy {
    Strict,
    Detach,
}

/// Terminal state for one supervised child session.
#[derive(Debug)]
pub(crate) enum SessionEnd {
    Exited(std::process::ExitStatus),
    Interrupted(i32),
    TimedOut,
    /// The child outcome is intentionally suppressed because teardown could
    /// not prove that every owned process stopped and was reaped.
    CleanupIncomplete,
}

pub(crate) const TEARDOWN_FAILURE_PREFIX: &str = "DOT_TEARDOWN_FAIL";

/// The refusal message an unpinned survivor produces. Callers and tests
/// match on it, so it stays the error's whole `Display` text; the typed
/// details ride alongside in [`UnpinnedSurvivors`].
const UNPINNED_SURVIVOR_MESSAGE: &str = "safe descendant delivery has no stable process authority";

/// Survivors named per refusal. A refusal is usually one lingering helper;
/// the cap only bounds what a pathological session can put in a warning.
const MAX_NAMED_SURVIVORS: usize = 4;

/// One live process that outlived a supervised session's leader and that
/// teardown could not stop safely, as observed when cleanup refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Survivor {
    pub(crate) pid: u32,
    pub(crate) parent: u32,
    /// The kernel's short command name, when it was still readable.
    pub(crate) name: Option<String>,
}

/// Portable fail-closed refusal: live session members outside the leader's
/// process group have no stable signal authority on this platform, so
/// teardown leaves them running rather than signal a possibly reused PID.
/// It gives them the length of the teardown to end by themselves first.
///
/// Carried as the `std::io::Error` payload of the supervision call's error
/// so existing `io::Result` plumbing is unchanged; callers that explain
/// teardown read it back with [`unpinned_survivors`]. A typical cause is a
/// fire-and-forget helper (a telemetry logger, say) that a hook's tools left
/// behind in their own process group, still holding the hook's descriptors.
pub(crate) struct UnpinnedSurvivors {
    /// The first [`MAX_NAMED_SURVIVORS`] unpinned members, by PID.
    pub(crate) survivors: Vec<Survivor>,
    /// Unpinned members past the cap.
    pub(crate) unnamed: usize,
    /// The leader's own exit status, when it exited before the refusal
    /// surfaced; set by the supervisor that reaped it.
    pub(crate) exit: Option<std::process::ExitStatus>,
}

impl std::fmt::Display for UnpinnedSurvivors {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(UNPINNED_SURVIVOR_MESSAGE)
    }
}

/// `io::Error`'s `Debug` prints its payload's `Debug`, and teardown
/// reporters log errors that way, so keep the refusal message in it too.
impl std::fmt::Debug for UnpinnedSurvivors {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UnpinnedSurvivors")
            .field("message", &UNPINNED_SURVIVOR_MESSAGE)
            .field("survivors", &self.survivors)
            .field("unnamed", &self.unnamed)
            .field("exit", &self.exit)
            .finish()
    }
}

impl std::error::Error for UnpinnedSurvivors {}

/// The unpinned-survivor details of a supervision error, if it is one.
pub(crate) fn unpinned_survivors(error: &std::io::Error) -> Option<&UnpinnedSurvivors> {
    error.get_ref()?.downcast_ref()
}

/// Teardown failed because a process outside the session still holds the
/// lease that the session's programs inherit. It started inside the session
/// and moved out of it, so nothing here can tell which process it is.
#[derive(Debug)]
struct LeaseStillOpen;

impl std::fmt::Display for LeaseStillOpen {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("owned subprocess lease remained open after bounded cleanup")
    }
}

impl std::error::Error for LeaseStillOpen {}

/// Why waiting for the end of the lease failed: usually it is still open, but
/// reading it can also go wrong, which says nothing about a process.
pub(crate) fn lease_failure(error: &std::io::Error) -> std::io::Error {
    if error.kind() == std::io::ErrorKind::TimedOut {
        std::io::Error::other(LeaseStillOpen)
    } else {
        std::io::Error::other(format!("cannot read the owned subprocess lease: {error}"))
    }
}

/// Whether teardown failed because a process that left the session still holds
/// its lease.
pub(crate) fn lease_still_open(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<LeaseStillOpen>())
}

/// Record the reaped leader's status on an unpinned-survivor refusal, so a
/// caller can tell "the command succeeded but left a helper" from "the
/// command failed". Any other error passes through untouched.
fn with_leader_exit(mut error: std::io::Error, status: std::process::ExitStatus) -> std::io::Error {
    if let Some(refusal) = error
        .get_mut()
        .and_then(|inner| inner.downcast_mut::<UnpinnedSurvivors>())
    {
        refusal.exit.get_or_insert(status);
    }
    error
}

/// Build the refusal for `members`, the live unpinned processes. Names are
/// read now, while the members are still live, because the error is only
/// rendered after teardown returns. Only the portable discovery path refuses
/// this way; Linux and Android pin escaped members through pidfds instead.
#[cfg_attr(any(target_os = "linux", target_os = "android"), allow(dead_code))]
fn unpinned_survivor_error<'a>(members: impl Iterator<Item = &'a ProcessInfo>) -> std::io::Error {
    let mut survivors = Vec::new();
    let mut unnamed = 0;
    for member in members {
        if survivors.len() < MAX_NAMED_SURVIVORS {
            survivors.push(Survivor {
                pid: member.pid,
                parent: member.parent,
                name: process_name(member),
            });
        } else {
            unnamed += 1;
        }
    }
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        UnpinnedSurvivors {
            survivors,
            unnamed,
            exit: None,
        },
    )
}

/// The processes below and including `leader`, each with whether it is one of
/// Git. `None` when the process table cannot be read in time.
pub(crate) fn command_processes(leader: u32) -> Option<Vec<(u32, bool)>> {
    let rows = process_snapshot(completion_snapshot_deadline())?;
    let mut pids = std::collections::BTreeSet::from([leader]);
    loop {
        // Children can come before their parents in the table.
        let found = pids.len();
        for row in &rows {
            if pids.contains(&row.parent) {
                pids.insert(row.pid);
            }
        }
        if pids.len() == found {
            break;
        }
    }
    Some(
        rows.iter()
            .filter(|row| row.live && pids.contains(&row.pid))
            .map(|row| {
                let git = raw_process_name(row).is_some_and(|name| name.starts_with(b"git"));
                (row.pid, git)
            })
            .collect(),
    )
}

/// The kernel's short command name for an observed `member`, best effort, for
/// display. A process chooses its own name, so nothing that could harm one may
/// depend on it.
fn process_name(member: &ProcessInfo) -> Option<String> {
    display_process_name(&raw_process_name(member)?)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn raw_process_name(member: &ProcessInfo) -> Option<Vec<u8>> {
    std::fs::read(format!("/proc/{}/comm", member.pid)).ok()
}

#[cfg(target_os = "macos")]
fn raw_process_name(member: &ProcessInfo) -> Option<Vec<u8>> {
    let pid = member.pid;
    let pid_i32 = i32::try_from(pid).ok()?;
    let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    let info = macos_bsd_read(pid, pid_i32, size).ok()?;
    // The member was observed in an earlier snapshot; a PID that exited and
    // was reused since must not lend the warning an unrelated name.
    if info.pbi_ppid != member.parent || info.pbi_pgid != member.group {
        return None;
    }
    // `pbi_name` holds the longer name when the kernel recorded one;
    // `pbi_comm` is the truncated executable name.
    let field = if info.pbi_name[0] != 0 {
        &info.pbi_name[..]
    } else {
        &info.pbi_comm[..]
    };
    Some(
        field
            .iter()
            .take_while(|byte| **byte != 0)
            .map(|byte| *byte as u8)
            .collect(),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn raw_process_name(_member: &ProcessInfo) -> Option<Vec<u8>> {
    None
}

/// Trim and neutralize a raw kernel command name for one-line display: a
/// process chooses its own name, so control bytes, bidi overrides, and line
/// separators must never reach a terminal or a persisted failure record.
/// Kernel short names are almost always ASCII, so anything else becomes `?`
/// rather than being classified character by character.
fn display_process_name(raw: &[u8]) -> Option<String> {
    let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
    let name: String = raw
        .iter()
        .map(|byte| {
            if byte.is_ascii_graphic() || *byte == b' ' {
                char::from(*byte)
            } else {
                '?'
            }
        })
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Teardown evidence of a session whose caller has no better place for it.
fn print_teardown_failure(error: &std::io::Error) {
    eprintln!("{TEARDOWN_FAILURE_PREFIX}: {error:?}");
}

fn end_after_cleanup(
    cleanup: std::io::Result<std::process::ExitStatus>,
    completed: SessionEnd,
) -> SessionEnd {
    end_after_cleanup_reported(cleanup, completed, &mut print_teardown_failure)
}

fn end_after_cleanup_reported(
    cleanup: std::io::Result<std::process::ExitStatus>,
    completed: SessionEnd,
    report: &mut dyn FnMut(&std::io::Error),
) -> SessionEnd {
    match cleanup {
        Ok(_) => completed,
        Err(error) => {
            report(&error);
            CLEANUP_INCOMPLETE.store(true, std::sync::atomic::Ordering::SeqCst);
            SessionEnd::CleanupIncomplete
        }
    }
}

#[cfg(test)]
fn decide_after_cleanup(
    cleanup: std::io::Result<std::process::ExitStatus>,
    deadline: Option<Instant>,
    deferred_error: Option<std::io::Error>,
    completed: impl FnOnce(std::process::ExitStatus) -> SessionEnd,
) -> std::io::Result<SessionEnd> {
    decide_after_cleanup_reported(
        cleanup,
        &deadline.into(),
        deferred_error,
        completed,
        &mut print_teardown_failure,
    )
}

fn decide_after_cleanup_reported(
    cleanup: std::io::Result<std::process::ExitStatus>,
    limit: &Limit,
    deferred_error: Option<std::io::Error>,
    completed: impl FnOnce(std::process::ExitStatus) -> SessionEnd,
    report: &mut dyn FnMut(&std::io::Error),
) -> std::io::Result<SessionEnd> {
    let status = match cleanup {
        Ok(status) => status,
        Err(error) => {
            report(&error);
            CLEANUP_INCOMPLETE.store(true, std::sync::atomic::Ordering::SeqCst);
            return Ok(SessionEnd::CleanupIncomplete);
        }
    };
    if let Some(signal) = received_signal() {
        return Ok(SessionEnd::Interrupted(signal));
    }
    if limit.ended() {
        return Ok(SessionEnd::TimedOut);
    }
    if let Some(error) = deferred_error {
        return Err(with_leader_exit(error, status));
    }
    Ok(completed(status))
}

struct StopOutcome {
    status: std::io::Result<std::process::ExitStatus>,
    tick_error: Option<std::io::Error>,
}

impl StopOutcome {
    fn into_result(self) -> std::io::Result<std::process::ExitStatus> {
        match (self.status, self.tick_error) {
            (_, Some(error)) => Err(error),
            (status, None) => status,
        }
    }
}

/// When a supervised command is stopped.
pub(crate) enum Limit {
    Never,
    At(Instant),
    /// When it stands still.
    Still(Stillness),
}

impl From<Option<Instant>> for Limit {
    fn from(deadline: Option<Instant>) -> Self {
        deadline.map_or(Limit::Never, Limit::At)
    }
}

impl Limit {
    /// Whether the running command `leader` has to be stopped now.
    fn ends(&mut self, leader: u32) -> bool {
        match self {
            Limit::Still(stillness) => stillness.ends(leader),
            _ => self.ended(),
        }
    }

    /// Whether the command was over its limit, asked once it has ended.
    fn ended(&self) -> bool {
        match self {
            Limit::Never => false,
            Limit::At(deadline) => Instant::now() >= *deadline,
            Limit::Still(stillness) => stillness.ended(),
        }
    }

    /// Do not count `waited` against the command.
    fn postpone(&mut self, waited: Duration) {
        if let Limit::At(deadline) = self {
            *deadline += waited;
        }
    }
}

/// Typed failure from an owned command whose output is captured. Callers that
/// guard durable mutations must distinguish cancellation and bounded-capture
/// rejection from an ordinary command failure instead of collapsing both to
/// an absent output value.
#[derive(Debug)]
pub(crate) enum SessionOutputError {
    Io(std::io::Error),
    Interrupted(i32),
    TimedOut,
    CaptureLimit,
    CleanupIncomplete,
}

/// Run one command in an owned session, polling cancellation and an optional
/// absolute deadline while the caller drains bounded output in `tick`.
///
/// The retained leader remains the session identity through teardown. Every
/// return path stops and reaps the child session, and a signal arriving during
/// normal teardown wins over the child's ordinary status.
pub(crate) fn supervise_session(
    command: Command,
    deadline: Option<Instant>,
    tick: impl FnMut(bool) -> std::io::Result<()>,
) -> std::io::Result<SessionEnd> {
    supervise_session_reported(command, deadline, tick, &mut print_teardown_failure)
}

/// [`supervise_session`], with the reason for an incomplete teardown handed to
/// `report` instead of stderr, for callers that explain it themselves.
pub(crate) fn supervise_session_reported(
    command: Command,
    deadline: Option<Instant>,
    tick: impl FnMut(bool) -> std::io::Result<()>,
    report: &mut dyn FnMut(&std::io::Error),
) -> std::io::Result<SessionEnd> {
    supervise_session_with_completion(
        command,
        deadline.into(),
        tick,
        || true,
        LingerPolicy::Strict,
        report,
    )
}

/// Run one command like [`supervise_session`], but detach lingering
/// descendants on normal completion instead of stopping them. See
/// [`LingerPolicy::Detach`]; only pinned deterministic leaf tools qualify.
pub(crate) fn supervise_session_detached(
    command: Command,
    deadline: Option<Instant>,
    tick: impl FnMut(bool) -> std::io::Result<()>,
) -> std::io::Result<SessionEnd> {
    supervise_session_with_completion(
        command,
        deadline.into(),
        tick,
        || true,
        LingerPolicy::Detach,
        &mut print_teardown_failure,
    )
}

fn supervise_session_with_completion(
    command: Command,
    mut limit: Limit,
    mut tick: impl FnMut(bool) -> std::io::Result<()>,
    mut completion_proven: impl FnMut() -> bool,
    linger: LingerPolicy,
    report: &mut dyn FnMut(&std::io::Error),
) -> std::io::Result<SessionEnd> {
    let mut child = match spawn_owned_session(command)? {
        OwnedLaunch::Live(child) => child,
        OwnedLaunch::Cancelled(signal) => return Ok(SessionEnd::Interrupted(signal)),
    };
    child.linger = linger;
    loop {
        // Cancellation owns the boundary before callers are allowed to
        // interpret another unit of child output. A tick may do more than
        // copy bytes (for example, acknowledging a provider prompt), so
        // invoking it first could release new work after the user interrupted
        // the command.
        if let Some(signal) = received_signal() {
            let stopped = child.stop_with_tick_outcome(libc::SIGTERM, false, &mut || tick(false));
            let _ = tick(true);
            return Ok(end_after_cleanup_reported(
                stopped.status,
                SessionEnd::Interrupted(signal),
                report,
            ));
        }
        if limit.ends(child.child().id()) {
            let stopped = child.stop_with_tick_outcome(libc::SIGTERM, false, &mut || tick(false));
            let deferred_error = stopped.tick_error.or_else(|| tick(true).err());
            return decide_after_cleanup_reported(
                stopped.status,
                &limit,
                deferred_error,
                |_| SessionEnd::TimedOut,
                report,
            );
        }
        if let Err(error) = tick(false) {
            // Preserve graceful process cleanup even when output delivery
            // fails; later ticks can still drain child-facing capture pipes.
            let stopped = child.stop_with_tick_outcome(libc::SIGTERM, false, &mut || tick(false));
            let _ = tick(true);
            return decide_after_cleanup_reported(
                stopped.status,
                &limit,
                Some(error),
                |_| SessionEnd::CleanupIncomplete,
                report,
            );
        }
        if let Some(signal) = received_signal() {
            let stopped = child.stop_with_tick_outcome(libc::SIGTERM, false, &mut || tick(false));
            let _ = tick(true);
            return Ok(end_after_cleanup_reported(
                stopped.status,
                SessionEnd::Interrupted(signal),
                report,
            ));
        }
        if limit.ends(child.child().id()) {
            let stopped = child.stop_with_tick_outcome(libc::SIGTERM, false, &mut || tick(false));
            let deferred_error = stopped.tick_error.or_else(|| tick(true).err());
            return decide_after_cleanup_reported(
                stopped.status,
                &limit,
                deferred_error,
                |_| SessionEnd::TimedOut,
                report,
            );
        }
        match exited(child.child()) {
            Ok(true) => {
                // Drain the already-exited child's bounded capture before
                // deciding whether normal completion is fully observed. A
                // short command commonly exits just before its socket EOF is
                // consumed; treating that harmless race as abnormal teardown
                // would run a host-wide descendant scan for every query.
                let drain_deadline = cleanup_deadline();
                let mut final_tick = tick(true);
                if final_tick.is_ok() && !completion_proven() {
                    // The leader is gone but output is undrained, so a
                    // lingering descendant still holds the pipes. Those
                    // holders are usually fire-and-forget helpers that
                    // would loiter for seconds; terminate the retained
                    // group once so they exit promptly instead of being
                    // waited out. Bytes already written stay buffered in
                    // the sockets (termination cannot retract them) and
                    // are collected by the bounded drain below, while
                    // anything still open afterwards takes the full path
                    // as before.
                    let _ = signal_group_result(child.child().id(), libc::SIGTERM);
                    let _ = signal_group_result(child.child().id(), libc::SIGCONT);
                }
                while final_tick.is_ok()
                    && !completion_proven()
                    && received_signal().is_none()
                    && !limit.ended()
                    && Instant::now() < drain_deadline
                {
                    std::thread::sleep(Duration::from_millis(1));
                    final_tick = tick(true);
                }
                let completion_proven = final_tick.is_ok() && completion_proven();
                let stopped =
                    child.stop_with_tick_outcome(libc::SIGTERM, completion_proven, &mut || {
                        tick(false)
                    });
                let trailing_tick = if completion_proven {
                    Ok(())
                } else {
                    tick(true)
                };
                let deferred_error = stopped
                    .tick_error
                    .or_else(|| final_tick.err())
                    .or_else(|| trailing_tick.err());
                // The command has ended in time, also if a program that has
                // nothing to do with it held the end up.
                limit.postpone(child.lease.waited_for_others);
                return decide_after_cleanup_reported(
                    stopped.status,
                    &limit,
                    deferred_error,
                    SessionEnd::Exited,
                    report,
                );
            }
            Ok(false) if limit.ends(child.child().id()) => {
                let stopped =
                    child.stop_with_tick_outcome(libc::SIGTERM, false, &mut || tick(false));
                let final_tick = tick(true);
                let deferred_error = stopped.tick_error.or_else(|| final_tick.err());
                return decide_after_cleanup_reported(
                    stopped.status,
                    &limit,
                    deferred_error,
                    |_| SessionEnd::TimedOut,
                    report,
                );
            }
            // One-millisecond exit polling: short commands dominate
            // supervised sessions, and a coarser quantum here overshoots
            // every reap by half its period on average.
            Ok(false) => {
                reap_orphans();
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => {
                let stopped =
                    child.stop_with_tick_outcome(libc::SIGTERM, false, &mut || tick(false));
                let _ = tick(true);
                return decide_after_cleanup_reported(
                    stopped.status,
                    &limit,
                    Some(error),
                    |_| SessionEnd::CleanupIncomplete,
                    report,
                );
            }
        }
    }
}

/// Private lifetime lease inherited across exec and by ordinary descendants.
/// The parent retains only the nonblocking reader: EOF after the retained
/// leader exits is kernel proof that no descendant still owns the write end,
/// so the common short-command path needs no host-wide process-table scan.
struct NestedControlWorker {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn nested_supervisor_belongs_to_session(pid: u32, leader: u32) -> bool {
    if pid == leader {
        return true;
    }
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // A shell or other cooperative launcher may retain the owned session and
    // wait for a nested Dot process instead of exec-replacing itself. The
    // private stream's peer credentials authenticate the claimed PID; its SID
    // then proves that peer is still inside the retained leader's boundary.
    unsafe { libc::getsid(pid) == leader as libc::pid_t }
}

impl NestedControlWorker {
    fn start(
        receiver: std::os::unix::net::UnixDatagram,
        expected_leader: u32,
        state: std::sync::Arc<std::sync::Mutex<NestedControlState>>,
    ) -> Self {
        use std::io::Read as _;
        use std::io::Write as _;

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stop = stop.clone();
        let thread = std::thread::spawn(move || {
            // Third tuple element is the insert instant: links younger
            // than the settle window skip liveness reads (see below).
            let mut links = std::collections::BTreeMap::<
                String,
                (u32, std::os::unix::net::UnixStream, Instant),
            >::new();
            // Boundaries that read EOF on the previous tick but have not
            // confirmed it yet (see the liveness scan below).
            let mut suspect = std::collections::HashSet::<String>::new();
            while !worker_stop.load(std::sync::atomic::Ordering::Acquire) {
                let mut received = 0usize;
                loop {
                    if received >= 128 {
                        // This is a per-tick work budget, not the protocol's
                        // capacity limit. Registered supervisors have already
                        // been recorded before their ACK, and an unprocessed
                        // publisher remains gated, so yielding here is safe.
                        break;
                    }
                    match receive_nested_registration(&receiver) {
                        Ok(Some(mut registration)) => {
                            received += 1;
                            let valid = nested_supervisor_belongs_to_session(
                                registration.pid,
                                expected_leader,
                            ) && !links.contains_key(&registration.boundary)
                                && links.len() < MAX_ACTIVE_NESTED_SESSIONS;
                            if !valid {
                                let mut state =
                                    state.lock().unwrap_or_else(|error| error.into_inner());
                                state.complete = false;
                                state.supervisors.clear();
                                links.clear();
                                suspect.clear();
                                break;
                            }
                            // Fail closed on a duplicate install: macOS has
                            // handed the same fd number out twice while the
                            // first entry still mapped it, so both entries
                            // would read one socket. Never acknowledge it.
                            let incoming_fd = std::os::fd::AsRawFd::as_raw_fd(&registration.link);
                            if links.values().any(|(_, link, _)| {
                                std::os::fd::AsRawFd::as_raw_fd(link) == incoming_fd
                            }) {
                                let mut state =
                                    state.lock().unwrap_or_else(|error| error.into_inner());
                                state.complete = false;
                                state.supervisors.clear();
                                links.clear();
                                suspect.clear();
                                break;
                            }
                            // Record before acknowledging: the ACK tells the
                            // publisher its registration is already visible,
                            // so the shared insert must land first. ACK-first
                            // let a burst's final insert land after every ACK
                            // and flaked convergence polls on loaded runners.
                            state
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .supervisors
                                .insert(registration.boundary.clone(), registration.pid);
                            if registration.link.write_all(&[1]).is_err() {
                                let mut state =
                                    state.lock().unwrap_or_else(|error| error.into_inner());
                                state.complete = false;
                                state.supervisors.clear();
                                links.clear();
                                suspect.clear();
                                break;
                            }
                            links.insert(
                                registration.boundary,
                                (registration.pid, registration.link, Instant::now()),
                            );
                        }
                        Ok(None) => break,
                        Err(_) => {
                            let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
                            state.complete = false;
                            state.supervisors.clear();
                            links.clear();
                            suspect.clear();
                            break;
                        }
                    }
                }
                let mut closed = Vec::new();
                let scan = Instant::now();
                for (boundary, (_pid, link, born)) in &mut links {
                    // Settle window: on macOS a freshly received link can
                    // read a sticky-but-spurious 0 for its first several
                    // milliseconds (16/64 died at insert age with no
                    // window; 4/64 still died at 5-7ms under a 5ms window,
                    // with back-to-back confirmatory reads also 0, peer
                    // held open throughout). 50ms is far past the observed
                    // window under any monotone-decay fit, and the
                    // tick-confirmation below absorbs any tail. Real peer
                    // closes persist, so the window only delays withdrawal
                    // detection for closes that land inside it.
                    if scan.saturating_duration_since(*born) < Duration::from_millis(50) {
                        continue;
                    }
                    let mut byte = [0u8; 1];
                    match link.read(&mut byte) {
                        Ok(0) => {
                            // Tick-confirmed EOF: a single 0 with no
                            // history merely flags the link suspect; only
                            // the second consecutive EOF removes it. A
                            // real peer close reads 0 on every tick (EOF
                            // is sticky), so confirmation costs one tick
                            // (1ms) of withdrawal latency. Inside the
                            // settle window above, spurious macOS 0s can
                            // repeat back-to-back, which is why fresh
                            // links skip reads entirely; out here any
                            // lone 0 is absorbed instead of removing a
                            // live link.
                            if suspect.contains(boundary.as_str()) {
                                suspect.remove(boundary.as_str());
                                closed.push(boundary.clone())
                            } else {
                                suspect.insert(boundary.clone());
                            }
                        }
                        Ok(_) => {
                            let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
                            state.complete = false;
                            state.supervisors.clear();
                            suspect.clear();
                            closed.extend(links.keys().cloned());
                            break;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            suspect.remove(boundary.as_str());
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                            suspect.remove(boundary.as_str());
                        }
                        Err(_) => {
                            suspect.remove(boundary.as_str());
                            closed.push(boundary.clone())
                        }
                    }
                }
                if !closed.is_empty() {
                    let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
                    for boundary in closed {
                        links.remove(&boundary);
                        suspect.remove(&boundary);
                        state.supervisors.remove(&boundary);
                    }
                }
                // One-millisecond control polling: session teardown joins
                // this worker, so a coarser quantum delays every normal
                // completion by half its period on average.
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for NestedControlWorker {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct SessionLease {
    reader: std::os::unix::net::UnixStream,
    parent_writer: Option<std::os::unix::net::UnixStream>,
    control_reader: Option<std::os::unix::net::UnixDatagram>,
    parent_control_writer: Option<std::os::unix::net::UnixDatagram>,
    control_state: std::sync::Arc<std::sync::Mutex<NestedControlState>>,
    control_worker: Option<NestedControlWorker>,
    ancestor_registration: Option<std::os::unix::net::UnixStream>,
    boundary: String,
    lease_inode: u64,
    /// How long the end of this session has waited for programs of others.
    waited_for_others: Duration,
    leader: Option<u32>,
    registration: Option<u64>,
}

impl SessionLease {
    fn install(command: &mut Command) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt as _;

        adopt_descendants()?;
        let boundary = new_session_boundary()?;
        let mut inherited_lease_fds = inherited_session_lease_fds(command)?;
        let inherited_control_fds = inherited_session_control_fds(command)?;
        let boundary_chain = session_boundary_chain(command, &boundary)?;
        let expected_parent_controls = usize::from(boundary_chain.len() > 1);
        if inherited_lease_fds.len() + 1 != boundary_chain.len()
            || inherited_control_fds.len() != expected_parent_controls
        {
            return Err(std::io::Error::other(
                "owned-session boundary, lease, and control chains differ",
            ));
        }
        let (reader, writer) = internal_stream_pair()?;
        let (control_reader, control_writer) = internal_datagram_pair()?;
        let lease_inode = {
            // SAFETY: the writer is a live socket owned here; fstat writes
            // only the local stat. Capture now: the parent drops its writer
            // at spawn, after which the inode is no longer observable here.
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(writer.as_raw_fd(), &mut stat) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            stat.st_ino as u64
        };
        reader.set_nonblocking(true)?;
        control_reader.set_nonblocking(true)?;
        let writer_fd = writer.as_raw_fd();
        let control_writer_fd = control_writer.as_raw_fd();
        if inherited_lease_fds.len() >= MAX_ANCESTOR_BOUNDARIES {
            return Err(std::io::Error::other(
                "too many inherited session lease descriptors",
            ));
        }
        inherited_lease_fds.push(writer_fd);
        command.env(SESSION_BOUNDARY_ENV, boundary_chain.join(":"));
        command.env(
            SESSION_LEASE_FDS_ENV,
            inherited_lease_fds
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(":"),
        );
        command.env(SESSION_CONTROL_FDS_ENV, control_writer_fd.to_string());
        // SAFETY: `writer_fd` remains owned by `Self` through spawn. The
        // callback performs only async-signal-safe fcntl calls after fork and
        // before exec, clearing CLOEXEC in the child process alone.
        unsafe {
            command.pre_exec(move || {
                for fd in inherited_lease_fds
                    .iter()
                    .chain(std::iter::once(&control_writer_fd))
                {
                    let flags = libc::fcntl(*fd, libc::F_GETFD);
                    if flags < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(*fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        // Publish only to the immediate parent and retain a private stream
        // that arbitrary target code never inherits. The parent must
        // authenticate and acknowledge this exact per-session registration
        // before `install` can return and the child can be authorized.
        let ancestor_registration = publish_nested_supervisor(&inherited_control_fds, &boundary)?;
        let control_state = std::sync::Arc::new(std::sync::Mutex::new(NestedControlState::new()));
        Ok(Self {
            reader,
            parent_writer: Some(writer),
            control_reader: Some(control_reader),
            parent_control_writer: Some(control_writer),
            control_state,
            control_worker: None,
            ancestor_registration,
            boundary,
            lease_inode,
            waited_for_others: Duration::ZERO,
            leader: None,
            registration: None,
        })
    }

    fn parent_spawned(&mut self, leader: u32, registration: u64) {
        self.parent_spawned_inner(leader);
        register_session_lease(leader, self.lease_inode);
        self.registration = Some(registration);
    }

    fn parent_spawned_foreground(&mut self, leader: u32) {
        self.parent_spawned_inner(leader);
    }

    fn parent_spawned_inner(&mut self, leader: u32) {
        self.parent_writer.take();
        self.parent_control_writer.take();
        let control_reader = self
            .control_reader
            .take()
            .expect("unstarted nested-supervisor control reader");
        self.control_worker = Some(NestedControlWorker::start(
            control_reader,
            leader,
            self.control_state.clone(),
        ));
        self.leader = Some(leader);
    }

    /// Wait until the lease is closed, after everything of the session has ended.
    ///
    /// Longer than `deadline` only while a program that is being started has a
    /// copy, since that says nothing about this session.
    fn await_closed(&mut self, deadline: Instant) -> std::io::Result<()> {
        let mut result = self.poll_closed(deadline);
        let late = Instant::now();
        let mut others = false;
        while result.is_err()
            && late.elapsed() < STARTING_CHILD_GRACE
            && starting_child_holds_lease(self.lease_inode)
        {
            others = true;
            result = self.poll_closed(Instant::now() + Duration::from_millis(100));
        }
        // It can have closed after the last look at the starting ones. That look
        // is a part of the wait too, and takes long on a busy host.
        let result = result.or_else(|_| self.poll_closed(Instant::now()));
        if others {
            self.waited_for_others = late.elapsed();
        }
        result
    }

    fn poll_closed(&mut self, deadline: Instant) -> std::io::Result<()> {
        poll_until(deadline, || {
            self.closed().map(|closed| closed.then_some(()))
        })
    }

    fn closed(&mut self) -> std::io::Result<bool> {
        loop {
            let mut byte = [0u8; 1];
            match self.reader.read(&mut byte) {
                Ok(0) => return Ok(true),
                // The lease protocol never writes payload bytes. Treat an
                // unexpected byte as evidence that a writer is still open;
                // bounded cleanup must not spin draining a hostile writer.
                Ok(_) => return Ok(false),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                // Darwin reports a momentarily exhausted socket buffer as
                // ENOBUFS (raw 55, surfaced as `Uncategorized`), not
                // `WouldBlock`; retry it like an interrupt.
                Err(error) if error.raw_os_error() == Some(libc::ENOBUFS) => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Block until the lease closes or `timeout` elapses, waking the
    /// instant the last writer goes away instead of polling on a sleep
    /// quantum. True survivors outlast the timeout and report still-open
    /// so the caller takes the full discovery path, exactly as before.
    /// A received cancellation signal likewise ends the wait early as
    /// still-open so the caller tears the session down promptly.
    fn wait_closed(&mut self, timeout: Duration) -> bool {
        use std::os::fd::AsRawFd as _;

        match self.closed() {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }
        let deadline = Instant::now() + timeout;
        loop {
            if received_signal().is_some() {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // The budget bounds waiting, not the condition: a
                // starved thread can arrive here with EOF long ready.
                // Re-check once instead of reporting a satisfied
                // condition as still open.
                return self.closed().unwrap_or(false);
            }
            let mut observed = libc::pollfd {
                fd: self.reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll observes one live socket and writes only the
            // local revents field before the bounded timeout expires.
            let ready = unsafe {
                libc::poll(
                    &mut observed,
                    1,
                    i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX),
                )
            };
            if ready > 0 {
                match self.closed() {
                    // A data byte (a protocol violation) or a spurious
                    // wakeup with an open lease re-polls the remainder
                    // rather than spinning or declaring victory.
                    Ok(false) => {}
                    Ok(true) => return true,
                    Err(_) => return false,
                }
            } else if ready == 0 {
                // poll(0) after millisecond truncation returns
                // without watching; EOF may have landed in the gap.
                // One nonblocking re-check keeps the timeout honest.
                return self.closed().unwrap_or(false);
            } else {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return false;
            }
        }
    }
}

/// Normal-completion kill verify window: after an optimistic group
/// kill for an open lease, the fast path waits this long for the lease
/// to close. Lingering holders at this point have already had the drain
/// (cooperative termination with output collection) and the capture
/// pipes are EOF, so there is no output left to be courteous about;
/// SIGKILL also catches holders with TERM blocked or ignored in
/// startup. On Linux/Android every group kill then goes through the
/// retained-group verify (slow deaths resolve without discovery), so this
/// wait only gives victims time to die before its first snapshot; only
/// moved-group survivors take the full discovery path. Portable builds
/// still use this wait's result directly.
const NORMAL_COMPLETION_KILL_VERIFY: Duration = Duration::from_millis(50);

/// Bounded kill verify with a test seam. `FORCE_KILL_VERIFY_TIMEOUT`
/// simulates the lease-wait timeout outcome (victims not yet observed
/// dead when the verify window ends, as in a loaded-host slow death),
/// so the post-timeout verify path stays pinned. `FORCE_KILL_VERIFY_CLOSED`
/// simulates the opposite early close (a SIGKILLed holder that closed its
/// files before becoming a zombie). Both fake only the wait result, not
/// victim death itself: the kill still lands and the victims still die
/// promptly.
fn kill_verify_closed(lease: &mut SessionLease) -> bool {
    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    if FORCE_KILL_VERIFY_TIMEOUT.load(std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    if FORCE_KILL_VERIFY_CLOSED.load(std::sync::atomic::Ordering::SeqCst) {
        return true;
    }
    lease.wait_closed(NORMAL_COMPLETION_KILL_VERIFY)
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        self.ancestor_registration.take();
        self.control_worker.take();
        if let (Some(leader), Some(registration)) = (self.leader.take(), self.registration.take()) {
            unregister_session_boundary(leader, registration);
            unregister_session_lease(leader);
        }
    }
}

/// Run a command as an owned session and translate its terminal state to a
/// shell-compatible status. This is the blocking-command boundary used by
/// repository operations that otherwise inherit their caller's streams.
pub(crate) fn run_session_status(command: Command, linger: LingerPolicy) -> i32 {
    match linger {
        LingerPolicy::Strict => session_end_status(supervise_session(command, None, |_| Ok(()))),
        LingerPolicy::Detach => {
            session_end_status(supervise_session_detached(command, None, |_| Ok(())))
        }
    }
}

/// Run a cooperative child without creating a new session, preserving the
/// caller's controlling terminal and foreground process group for prompts.
/// The child must own and stop any subprocesses it creates (Git/SSH and sudo
/// provide that contract); Dot retains the direct child handle for bounded
/// TERM/KILL/reap on cancellation. Normal completion trusts the reaped
/// leader status even when a benign daemon outlives it with the lease
/// open (shell parity); only cancellation and timeout stay strict.
pub(crate) fn run_foreground_status(command: Command) -> i32 {
    session_end_status(supervise_child_with_policy(
        command,
        Limit::Never,
        |_| Ok(()),
        ForegroundLeasePolicy::TrustLeader,
    ))
}

/// Run a cooperative foreground child like [`run_foreground_status`],
/// but pipe its stdout and forward every drained chunk to `out`
/// instead of inheriting the descriptor.
///
/// A header written through the output relay races an inheriting
/// child's direct descriptor writes: the relay child process may
/// forward the header only after git already wrote its first line,
/// printing body-before-header under load. Forwarding keeps a
/// single writer (the relay) so relayed output stays ordered.
/// Stderr stays inherited so progress keeps streaming; stdin is the
/// caller's. Forwarding is unbounded by design (the relay owns
/// backpressure), so a whole-repo diff never trips a capture limit.
pub(crate) fn run_foreground_forward_stdout(command: Command, out: &mut dyn std::io::Write) -> i32 {
    run_foreground_forward(command, Forwarded::Stdout, out, Limit::Never)
}

/// Preserve terminal detection for caller-visible Git output without letting
/// its descriptor writes overtake headers queued in the output relay. Git
/// remains responsible for pager selection and color policy; redirected output
/// keeps the ordinary capture transport, so scripts still receive raw bytes.
pub(crate) fn run_foreground_forward_stdout_terminal(
    command: Command,
    out: &mut dyn std::io::Write,
) -> i32 {
    use std::io::IsTerminal as _;
    if std::io::stdout().is_terminal() {
        if let Some((master, slave)) = forward_terminal() {
            return foreground_job::run(command, out, master, slave);
        }
    }
    run_foreground_forward_stdout(command, out)
}

/// Run a cooperative foreground child like [`run_foreground_status`],
/// but pipe its stderr and forward every drained chunk to `err`
/// instead of inheriting the descriptor.
///
/// A live progress row is drawn through the output relay; a child
/// writing straight to the inherited descriptor lands at the end of
/// that unfinished row (and races the relay's queue). Forwarding
/// keeps one ordered writer, so the caller's stream can start the
/// diagnostic on a fresh line. Stdin and stdout stay the caller's,
/// so prompts (which use the controlling terminal) keep working.
/// Returns [`TIMED_OUT_STATUS`] for a child stopped at its limit.
pub(crate) fn run_foreground_forward_stderr(
    command: Command,
    err: &mut dyn std::io::Write,
    limit: Limit,
) -> i32 {
    run_foreground_forward(command, Forwarded::Stderr, err, limit)
}

/// [`run_foreground_forward_stderr`] for a child that may talk to the
/// user's terminal: its stderr is a private pseudo-terminal sized like
/// ours, so a child that checks `isatty(2)` before printing a notice (an
/// OpenSSH security-key "Confirm user presence" line, a credential helper)
/// still prints it, and the bytes still reach `err` in order with Dot's
/// other output. Output processing is off on that terminal, so newlines
/// arrive unchanged. Falls back to the plain pipe when no pseudo-terminal
/// can be opened.
pub(crate) fn run_foreground_forward_stderr_terminal(
    command: Command,
    err: &mut dyn std::io::Write,
    limit: Limit,
) -> i32 {
    match forward_terminal() {
        Some((master, slave)) => {
            run_foreground_forward_with(command, Forwarded::Stderr, err, limit, master, slave)
        }
        None => run_foreground_forward(command, Forwarded::Stderr, err, limit),
    }
}

/// Open a private forwarding terminal with a nonblocking master, close-on-exec
/// descriptors and output processing disabled. The real terminal still owns
/// stdin and the foreground process group, so pagers and prompts read input
/// normally while output remains ordered through the relay.
fn forward_terminal() -> Option<(ForwardReader, Stdio)> {
    use std::os::fd::FromRawFd as _;

    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ only fills the zeroed winsize it is handed.
    let sized = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ as _, &mut size) } == 0;
    let pass = fork_pass();
    let (master, slave) = terminal_pair()?;
    // Move both above the standard descriptors (one closed at entry must not
    // be reused) with close-on-exec set in the same step.
    let lift = |fd: i32| {
        // SAFETY: F_DUPFD_CLOEXEC duplicates a descriptor openpty returned,
        // which is closed right after either way.
        let lifted = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
        unsafe { libc::close(fd) };
        (lifted >= 0).then_some(lifted)
    };
    let (master, slave) = (lift(master), lift(slave));
    drop(pass);
    let (master, slave) = match (master, slave) {
        (Some(master), Some(slave)) => (master, slave),
        (master, slave) => {
            for fd in [master, slave].into_iter().flatten() {
                // SAFETY: closes a descriptor lifted above.
                unsafe { libc::close(fd) };
            }
            return None;
        }
    };
    // SAFETY: the lifted descriptors are uniquely owned.
    let master = unsafe { std::fs::File::from_raw_fd(master) };
    let slave = unsafe { std::os::fd::OwnedFd::from_raw_fd(slave) };
    use std::os::fd::AsRawFd as _;
    // SAFETY: fcntl/tcgetattr/tcsetattr act on the descriptors just opened.
    let prepared = unsafe {
        let mut attributes: libc::termios = std::mem::zeroed();
        libc::fcntl(
            master.as_raw_fd(),
            libc::F_SETFL,
            libc::fcntl(master.as_raw_fd(), libc::F_GETFL) | libc::O_NONBLOCK,
        ) == 0
            && libc::tcgetattr(slave.as_raw_fd(), &mut attributes) == 0
            && {
                attributes.c_oflag &= !libc::OPOST;
                libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &attributes) == 0
            }
            && (!sized || libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ as _, &size) == 0)
    };
    if !prepared {
        return None;
    }
    let child_end = slave.try_clone().ok()?;
    let reader = ForwardReader::Terminal {
        master,
        _slave: slave,
    };
    Some((reader, Stdio::from(child_end)))
}

/// Allocate through the API-21-compatible primitives on Linux and Android.
/// Sharing that path exercises Termux's allocator in ordinary Linux tests;
/// Bionic's `openpty` symbol would require API 23 at link time.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn terminal_pair() -> Option<(i32, i32)> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, IntoRawFd as _};
    // SAFETY: each successful descriptor is uniquely owned until transferred.
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        if master < 0 {
            return None;
        }
        let master = std::os::fd::OwnedFd::from_raw_fd(master);
        let fd = master.as_raw_fd();
        let mut name = [0 as libc::c_char; 128];
        if libc::grantpt(fd) != 0
            || libc::unlockpt(fd) != 0
            || libc::ptsname_r(fd, name.as_mut_ptr(), name.len()) != 0
        {
            return None;
        }
        let slave = libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        if slave < 0 {
            return None;
        }
        Some((master.into_raw_fd(), slave))
    }
}

/// BSD platforms provide `openpty` at the supported deployment targets.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn terminal_pair() -> Option<(i32, i32)> {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes both descriptors; optional pointers are null.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (opened == 0).then_some((master, slave))
}

/// Which descriptor [`run_foreground_forward`] pipes.
enum Forwarded {
    Stdout,
    Stderr,
}

/// The parent's end of a forwarded child descriptor.
enum ForwardReader {
    /// A private socket ([`SessionCapture`]).
    Socket(SessionCapture),
    /// A pseudo-terminal master ([`forward_terminal`]).
    Terminal {
        master: std::fs::File,
        /// Our own copy of the child's end, open for as long as we read. When
        /// the last copy closes, macOS waits about half a second for the
        /// output to be read and then discards it, so a finished child's last
        /// lines vanished whenever Dot was late: a busy host, or a slow
        /// terminal that Dot was writing to. The end of the output is the end
        /// of the child, never an end of file here, so holding this cannot
        /// keep Dot waiting. Declared after `master`: closing that first
        /// spares the same wait when unread output is given up.
        _slave: std::os::fd::OwnedFd,
    },
}

/// Keep the forwarding terminal aligned with the user's terminal. The pager
/// belongs to the real foreground group, so its original SIGWINCH can arrive
/// before our next drain tick updates its stdout's size. Notify that same
/// foreground job again after a size change; unchanged sizes never signal.
fn sync_terminal_size(master: &std::fs::File, group: Option<u32>) {
    use std::os::fd::AsRawFd as _;
    // SAFETY: both ioctls only access the live winsize locals. The master is
    // owned by the reader; the real stdout descriptor is only inspected.
    unsafe {
        let mut source: libc::winsize = std::mem::zeroed();
        let mut target: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ as _, &mut source) != 0
            || libc::ioctl(master.as_raw_fd(), libc::TIOCGWINSZ as _, &mut target) != 0
            || (
                source.ws_row,
                source.ws_col,
                source.ws_xpixel,
                source.ws_ypixel,
            ) == (
                target.ws_row,
                target.ws_col,
                target.ws_xpixel,
                target.ws_ypixel,
            )
        {
            return;
        }
        if libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &source) != 0 {
            return;
        }
        if let Some(group) = group {
            // The foreground-job owner retains this leader until its last
            // drain, so this group cannot be reused during notification.
            libc::kill(-(group as i32), libc::SIGWINCH);
        } else if libc::tcgetpgrp(libc::STDOUT_FILENO) == libc::getpgrp() {
            // This is the same foreground job the terminal resize targets,
            // including Git's pager descendants. Never notify another job.
            libc::kill(0, libc::SIGWINCH);
        }
    }
}

impl ForwardReader {
    /// Move up to `budget` available bytes into `output` without blocking.
    fn drain(&mut self, output: &mut Vec<u8>, budget: usize) -> std::io::Result<()> {
        self.drain_for_group(output, budget, None)
    }

    /// Drain with optional authority over a retained foreground job's group.
    fn drain_for_group(
        &mut self,
        output: &mut Vec<u8>,
        budget: usize,
        group: Option<u32>,
    ) -> std::io::Result<()> {
        match self {
            ForwardReader::Socket(reader) => {
                let mut remaining = usize::MAX;
                reader
                    .drain(output, &mut remaining, budget, false)
                    .map(|_| ())
            }
            ForwardReader::Terminal { master, .. } => {
                use std::io::Read as _;
                sync_terminal_size(master, group);
                let mut drained = 0;
                let mut chunk = [0u8; 8192];
                while drained < budget {
                    let available = (budget - drained).min(chunk.len());
                    match master.read(&mut chunk[..available]) {
                        Ok(0) => break,
                        Ok(count) => {
                            drained += count;
                            output.extend_from_slice(&chunk[..count]);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        // The terminal was hung up: nothing more can come.
                        Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            }
        }
    }
}

/// Shared body of the foreground forwarders: pipe one descriptor of a
/// cooperative foreground child and forward each drained chunk to `sink`.
fn run_foreground_forward(
    command: Command,
    forwarded: Forwarded,
    sink: &mut dyn std::io::Write,
    limit: Limit,
) -> i32 {
    let (reader, writer) = match SessionCapture::new() {
        Ok(pair) => pair,
        Err(_) => return 127,
    };
    run_foreground_forward_with(
        command,
        forwarded,
        sink,
        limit,
        ForwardReader::Socket(reader),
        writer,
    )
}

/// [`run_foreground_forward`] over an already opened reader and the child's
/// end of it.
fn run_foreground_forward_with(
    mut command: Command,
    forwarded: Forwarded,
    sink: &mut dyn std::io::Write,
    limit: Limit,
    reader: ForwardReader,
    writer: Stdio,
) -> i32 {
    match forwarded {
        Forwarded::Stdout => command.stdout(writer),
        Forwarded::Stderr => command.stderr(writer),
    };
    session_end_status(supervise_child_with_policy(
        command,
        limit,
        forward_drained(reader, sink),
        ForegroundLeasePolicy::TrustLeader,
    ))
}

/// Run a command in a session of its own, where it can be stopped with all that
/// it started but cannot ask the user, and forward its stderr like
/// [`run_foreground_forward_stderr`]. Daemons that outlive it are left alone.
pub(crate) fn run_session_forward_stderr(
    mut command: Command,
    err: &mut dyn std::io::Write,
    limit: Limit,
) -> i32 {
    let Ok((reader, writer)) = SessionCapture::new() else {
        return 127;
    };
    command.stderr(writer);
    session_end_status(supervise_session_with_completion(
        command,
        limit,
        forward_drained(ForwardReader::Socket(reader), err),
        || true,
        LingerPolicy::Detach,
        &mut print_teardown_failure,
    ))
}

/// A supervisor's tick that forwards what `reader` has to `sink`.
fn forward_drained(
    mut reader: ForwardReader,
    sink: &mut dyn std::io::Write,
) -> impl FnMut(bool) -> std::io::Result<()> {
    let prompting = matches!(reader, ForwardReader::Terminal { .. });
    let mut scratch = Vec::new();
    let mut sink_failed = false;
    move |final_pass| {
        let budget = if final_pass {
            COMMAND_CAPTURE_FINAL_BYTES
        } else {
            COMMAND_CAPTURE_TICK_BYTES
        };
        reader.drain(&mut scratch, budget)?;
        let delivered = if sink_failed {
            Ok(())
        } else {
            sink.write_all(&scratch).and_then(|()| {
                // A terminal child can end mid-line while waiting for the
                // user. Flush that notice instead of holding its fragment.
                if prompting && !scratch.is_empty() {
                    sink.flush()
                } else {
                    Ok(())
                }
            })
        };
        // A failed write may already have delivered a prefix. Never replay
        // that chunk or re-enter the failed sink on later teardown ticks;
        // keep draining the child into bounded discard-only storage.
        scratch.clear();
        sink_failed |= delivered.is_err();
        delivered
    }
}

fn session_end_status(end: std::io::Result<SessionEnd>) -> i32 {
    match end {
        Ok(SessionEnd::Exited(status)) => status.code().unwrap_or_else(|| {
            use std::os::unix::process::ExitStatusExt as _;
            status.signal().map_or(127, |signal| 128 + signal)
        }),
        Ok(SessionEnd::Interrupted(signal)) => 128 + signal,
        Ok(SessionEnd::CleanupIncomplete) => CLEANUP_INCOMPLETE_STATUS,
        Ok(SessionEnd::TimedOut) => TIMED_OUT_STATUS,
        Err(_) => 127,
    }
}

struct SessionCapture {
    reader: std::os::unix::net::UnixStream,
    closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SessionCapture {
    fn new() -> std::io::Result<(Self, Stdio)> {
        let (reader, writer) = internal_stream_pair()?;
        reader.set_nonblocking(true)?;
        Ok((
            Self {
                reader,
                closed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
            Stdio::from(std::os::fd::OwnedFd::from(writer)),
        ))
    }

    fn closed_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.closed.clone()
    }

    fn drain(
        &mut self,
        output: &mut Vec<u8>,
        remaining: &mut usize,
        budget: usize,
        discard: bool,
    ) -> std::io::Result<bool> {
        let mut drained = 0;
        let mut overflow = false;
        while drained < budget {
            let mut chunk = [0u8; 8192];
            let available = (budget - drained).min(chunk.len());
            match self.reader.read(&mut chunk[..available]) {
                Ok(0) => {
                    self.closed
                        .store(true, std::sync::atomic::Ordering::Release);
                    break;
                }
                Ok(count) => {
                    drained += count;
                    if discard || count > *remaining {
                        overflow |= !discard;
                        *remaining = 0;
                    } else {
                        output.extend_from_slice(&chunk[..count]);
                        *remaining -= count;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(overflow)
    }
}

/// Run an inspection command in an owned session while draining both output
/// streams into one cumulative bound. Cancellation stops the whole session;
/// overflow changes subsequent ticks to drain-only teardown and returns a
/// stable error instead of retaining more data.
pub(crate) fn run_session_output(
    command: Command,
    deadline: Option<Instant>,
    limit: usize,
    linger: LingerPolicy,
) -> std::io::Result<Output> {
    run_session_output_typed(command, deadline, limit, linger).map_err(|error| match error {
        SessionOutputError::Io(error) => error,
        SessionOutputError::Interrupted(_) => std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "subprocess interrupted by signal",
        ),
        SessionOutputError::TimedOut => std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "subprocess exceeded its deadline",
        ),
        SessionOutputError::CaptureLimit => std::io::Error::other(COMMAND_CAPTURE_LIMIT_ERROR),
        SessionOutputError::CleanupIncomplete => {
            std::io::Error::other("owned subprocess cleanup could not be verified")
        }
    })
}

pub(crate) fn run_session_output_typed(
    command: Command,
    deadline: Option<Instant>,
    limit: usize,
    linger: LingerPolicy,
) -> std::result::Result<Output, SessionOutputError> {
    run_session_output_inner(command, deadline.into(), limit, linger, None)
}

/// [`run_session_output_typed`] for a command that talks to a remote: it is
/// stopped when it stands still for `patience`.
pub(crate) fn run_session_output_unless_still(
    command: Command,
    patience: Duration,
    linger: LingerPolicy,
) -> std::result::Result<Output, SessionOutputError> {
    let still = Limit::Still(Stillness::new(patience, false));
    run_session_output_inner(command, still, COMMAND_CAPTURE_LIMIT_BYTES, linger, None)
}

/// [`run_session_output_typed`] for speculative work the caller may stop
/// needing: once `abandon` is set, the next supervision tick stops the
/// session through the ordinary graceful teardown and the call fails. The
/// owner can then join its worker promptly instead of waiting for a slow
/// remote to answer a question nobody will read.
pub(crate) fn run_session_output_abandonable(
    command: Command,
    deadline: Option<Instant>,
    limit: usize,
    linger: LingerPolicy,
    abandon: &std::sync::atomic::AtomicBool,
) -> std::result::Result<Output, SessionOutputError> {
    run_session_output_inner(command, deadline.into(), limit, linger, Some(abandon))
}

fn run_session_output_inner(
    mut command: Command,
    stop: Limit,
    limit: usize,
    linger: LingerPolicy,
    abandon: Option<&std::sync::atomic::AtomicBool>,
) -> std::result::Result<Output, SessionOutputError> {
    let (mut stdout_reader, stdout_writer) =
        SessionCapture::new().map_err(SessionOutputError::Io)?;
    let (mut stderr_reader, stderr_writer) =
        SessionCapture::new().map_err(SessionOutputError::Io)?;
    let stdout_closed = stdout_reader.closed_flag();
    let stderr_closed = stderr_reader.closed_flag();
    command.stdout(stdout_writer).stderr(stderr_writer);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut remaining = limit;
    let mut overflowed = false;
    let mut abandon_reported = false;
    let end = supervise_session_with_completion(
        command,
        stop,
        |final_pass| {
            // Report abandonment once, from a live tick. Teardown keeps
            // calling the tick to drain the capture pipes, and a writer
            // blocked on a full pipe must still be able to observe its
            // stop signal and exit.
            if !final_pass
                && !abandon_reported
                && abandon.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
            {
                abandon_reported = true;
                return Err(std::io::Error::other("abandoned by owner"));
            }
            let budget = if final_pass {
                COMMAND_CAPTURE_FINAL_BYTES
            } else {
                COMMAND_CAPTURE_TICK_BYTES
            };
            let stdout_overflow =
                stdout_reader.drain(&mut stdout, &mut remaining, budget, overflowed)?;
            let stderr_overflow = stderr_reader.drain(
                &mut stderr,
                &mut remaining,
                budget,
                overflowed || stdout_overflow,
            )?;
            overflowed |= stdout_overflow || stderr_overflow;
            if overflowed {
                Err(std::io::Error::other(COMMAND_CAPTURE_LIMIT_ERROR))
            } else {
                Ok(())
            }
        },
        || {
            stdout_closed.load(std::sync::atomic::Ordering::Acquire)
                && stderr_closed.load(std::sync::atomic::Ordering::Acquire)
        },
        linger,
        &mut print_teardown_failure,
    );
    let end = match end {
        Ok(end) => end,
        Err(_) if overflowed => return Err(SessionOutputError::CaptureLimit),
        Err(error) => return Err(SessionOutputError::Io(error)),
    };
    match end {
        SessionEnd::Exited(status) => Ok(Output {
            status,
            stdout,
            stderr,
        }),
        SessionEnd::Interrupted(signal) => Err(SessionOutputError::Interrupted(signal)),
        SessionEnd::TimedOut => Err(SessionOutputError::TimedOut),
        SessionEnd::CleanupIncomplete => Err(SessionOutputError::CleanupIncomplete),
    }
}

/// Launch a cooperative foreground child behind the same signal/registration
/// authorization barrier as an isolated session, without changing its process
/// group or controlling terminal.
/// Outcome of an owned launch: either the live child or the signal that
/// cancelled it. The cancelling signal travels with the decision, captured
/// where it was observed: re-reading the global latch afterwards races a
/// concurrent owner resetting it (parallel test installs), which strands a
/// cancellation without its cause.
pub(crate) enum OwnedLaunch<T> {
    Live(T),
    Cancelled(i32),
}

#[cfg(test)]
impl<T> OwnedLaunch<T> {
    pub(crate) fn into_live(self) -> Option<T> {
        match self {
            OwnedLaunch::Live(child) => Some(child),
            OwnedLaunch::Cancelled(_) => None,
        }
    }
}

/// One registrar verdict for an owned launch: the pre-exec child's PID, the
/// retained registration, and the cancelling signal captured where observed.
/// `signal` is the single source of truth — `None` authorizes the launch —
/// so the spawning thread never re-reads the global latch after the verdict.
struct LaunchDecision<R> {
    pid: u32,
    registration: Option<R>,
    signal: Option<i32>,
}

fn spawn_owned_child(command: Command) -> std::io::Result<OwnedLaunch<OwnedChild>> {
    spawn_owned_child_authorized(command, |_| Ok(()))
}

/// Run an optional parent-side handoff after retaining the child's identity
/// and before authorizing exec. Foreground jobs use this barrier to transfer
/// the controlling terminal without letting a fast pager read while background.
fn spawn_owned_child_authorized(
    mut command: Command,
    authorize: impl FnOnce(u32) -> std::io::Result<()> + Send + 'static,
) -> std::io::Result<OwnedLaunch<OwnedChild>> {
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;

    let mut blocked = BlockedLaunchSignals::install()?;
    let launch = StatusChildLaunch::begin();
    if let Some(signal) = received_signal() {
        return Ok(OwnedLaunch::Cancelled(signal));
    }
    let (mut ready_parent, ready_child) = internal_stream_pair()?;
    let (mut authorize_parent, authorize_child) = internal_stream_pair()?;
    // A foreground child stays in Dot's controlling terminal group, but it
    // still needs a private lifetime/control boundary.  In a nested Dot this
    // registration tells the immediate ancestor to delegate the subtree to
    // this process while it owns the child's retained status.
    let mut lease = SessionLease::install(&mut command)?;
    let ready_fd = ready_child.as_raw_fd();
    let authorize_fd = authorize_child.as_raw_fd();
    let ready_parent_fd = ready_parent.as_raw_fd();
    let authorize_parent_fd = authorize_parent.as_raw_fd();
    let previous = blocked.previous();
    // SAFETY: the callback performs only async-signal-safe libc operations.
    // The child cannot exec until the registrar has retained its exact status
    // identity and has rechecked cancellation.
    unsafe {
        command.pre_exec(move || {
            libc::close(ready_parent_fd);
            libc::close(authorize_parent_fd);
            let pid = libc::getpid() as u32;
            let bytes = pid.to_ne_bytes();
            let mut written = 0usize;
            while written < bytes.len() {
                let count = libc::write(
                    ready_fd,
                    bytes[written..].as_ptr().cast(),
                    bytes.len() - written,
                );
                if count < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                written += count as usize;
            }
            libc::close(ready_fd);
            let mut decision = 0u8;
            loop {
                let count = libc::read(authorize_fd, (&mut decision as *mut u8).cast(), 1);
                if count == 1 {
                    break;
                }
                if count < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                    continue;
                }
                return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
            }
            libc::close(authorize_fd);
            if decision != 1 {
                return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
            }
            reset_child_signal_dispositions()?;
            let error = libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
            if error == 0 {
                Ok(())
            } else {
                Err(std::io::Error::from_raw_os_error(error))
            }
        });
    }
    let registrar_mask = blocked.previous();
    let pass = LaunchPass::default();
    let forked = pass.clone();
    let registrar = std::thread::spawn(
        move || -> std::io::Result<LaunchDecision<StatusChildRegistration>> {
            let error = unsafe {
                libc::pthread_sigmask(libc::SIG_SETMASK, &registrar_mask, std::ptr::null_mut())
            };
            if error != 0 {
                let _ = authorize_parent.write_all(&[0]);
                return Err(std::io::Error::from_raw_os_error(error));
            }
            let mut bytes = [0u8; std::mem::size_of::<u32>()];
            let heard = ready_parent.read_exact(&mut bytes);
            forked.give_back();
            if let Err(error) = heard {
                let _ = authorize_parent.write_all(&[0]);
                return Err(error);
            }
            let pid = u32::from_ne_bytes(bytes);
            let mut registration = None;
            let mut signal = received_signal();
            if signal.is_none() {
                registration = Some(StatusChildRegistration::new(pid));
                authorize(pid)?;
                if let Some(observed) = received_signal() {
                    registration.take();
                    signal = Some(observed);
                }
            }
            authorize_parent.write_all(&[u8::from(signal.is_none())])?;
            Ok(LaunchDecision {
                pid,
                registration,
                signal,
            })
        },
    );
    let spawned = spawn_with_eagain_retry(&mut command, &pass);
    drop(command);
    drop(ready_child);
    drop(authorize_child);
    let decision = match registrar.join() {
        Ok(Ok(decision)) => decision,
        Ok(Err(error)) => {
            let error = match spawned {
                Ok(mut child) => abandoned_launch_error(error, &mut child),
                Err(spawn_error) => originating_launch_error(error, spawn_error),
            };
            blocked.restore()?;
            return Err(error);
        }
        Err(_) => {
            if let Ok(mut child) = spawned {
                let _ = child.kill();
                let _ = wait_child_until(&mut child, cleanup_deadline());
            }
            blocked.restore()?;
            return Err(std::io::Error::other("child launch registrar panicked"));
        }
    };
    let child = match spawned {
        Ok(child) if decision.signal.is_none() && child.id() == decision.pid => child,
        Ok(mut child) => {
            drop(decision.registration);
            let _ = child.kill();
            let _ = wait_child_until(&mut child, cleanup_deadline());
            blocked.restore()?;
            if let Some(signal) = decision.signal {
                return Ok(OwnedLaunch::Cancelled(signal));
            }
            return Err(std::io::Error::other(
                "child launch authorization did not match its retained identity",
            ));
        }
        Err(error) => {
            drop(decision.registration);
            blocked.restore()?;
            if let Some(signal) = decision.signal {
                return Ok(OwnedLaunch::Cancelled(signal));
            }
            return Err(error);
        }
    };
    let registration = decision
        .registration
        .expect("authorized foreground child has status registration");
    lease.parent_spawned_foreground(child.id());
    let owned = OwnedChild::from_registered_with_lease(child, registration, lease);
    if let Err(error) = blocked.restore() {
        drop(owned);
        return Err(error);
    }
    drop(launch);
    Ok(OwnedLaunch::Live(owned))
}

/// How `supervise_child` treats a session lease left open past the
/// leader's normal completion (a descendant outlived the leader).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ForegroundLeasePolicy {
    /// Provider contract: the provider owns its dependency-manager
    /// descendants explicitly (`owned-subprocess-cancellation-v1`),
    /// so an open lease past leader exit is `CleanupIncomplete`
    /// (125), never the leader status.
    Strict,
    /// Passthrough (git fetch/push, the pull streaming fallback,
    /// interactive sudo): no ownership contract covers the child's
    /// daemons (an ssh mux master legitimately inherits the lease),
    /// so normal completion reports the reaped leader status like
    /// the shell instead of 125. A timeout stops the child and its own
    /// children, but accepts one that ignores the signal. Cancellation
    /// keeps the strict outcome.
    TrustLeader,
}

/// Run a cooperative child in the caller's process group.
///
/// This boundary is for a child that must retain the caller's controlling
/// terminal and promises to stop every process tree it creates. Dot therefore
/// signals and reaps only the exact retained child PID; group delivery would
/// also target Dot and the invoking shell.
#[cfg(test)]
pub(crate) fn supervise_child(
    command: Command,
    deadline: Option<Instant>,
    tick: impl FnMut(bool) -> std::io::Result<()>,
) -> std::io::Result<SessionEnd> {
    supervise_child_with_policy(
        command,
        deadline.into(),
        tick,
        ForegroundLeasePolicy::Strict,
    )
}

/// [`supervise_child`] with an explicit open-lease policy: the
/// provider path always runs [`ForegroundLeasePolicy::Strict`];
/// shell-parity passthrough runs
/// [`ForegroundLeasePolicy::TrustLeader`].
pub(crate) fn supervise_child_with_policy(
    command: Command,
    limit: Limit,
    tick: impl FnMut(bool) -> std::io::Result<()>,
    policy: ForegroundLeasePolicy,
) -> std::io::Result<SessionEnd> {
    supervise_foreground(command, limit, tick, policy, |error| {
        eprintln!("{TEARDOWN_FAILURE_PREFIX}: {error}");
    })
}

/// Report cleanup evidence through the caller's ordered output boundary.
/// Post-exit ticks may repeat while the lease is open; they must drain only,
/// deferring event interpretation until the provider's exit is classified.
pub(crate) fn supervise_child_reported(
    command: Command,
    deadline: Option<Instant>,
    tick: impl FnMut(bool) -> std::io::Result<()>,
    report: impl FnMut(&std::io::Error),
) -> std::io::Result<SessionEnd> {
    supervise_foreground(
        command,
        deadline.into(),
        tick,
        ForegroundLeasePolicy::Strict,
        report,
    )
}

fn is_lease_failure(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<ForegroundLeaseFailure>())
}

/// Ask everything below the unreaped foreground child `leader` to end. It is
/// left stopped, for the caller to end and resume.
///
/// The child shares the terminal and the process group with Dot, so there is no
/// group to signal. A program that asks for a passphrase would go on reading the
/// terminal, without echo, after Dot has returned it to the shell. A stopped
/// parent collects none of its children, so their numbers stay theirs, also
/// when they end meanwhile.
///
/// This takes one walk over the process table for each level of the tree. On a
/// busy host a single one can use up most of the teardown grace, and a level
/// that is not reached keeps running, so the walks have the longer budget.
fn end_descendants(leader: u32) {
    let deadline = completion_snapshot_deadline();
    signal_pid(leader, libc::SIGSTOP);
    let mut parents = vec![leader];
    let mut found = Vec::new();
    while let Some(rows) = process_snapshot(deadline) {
        parents = rows
            .iter()
            .filter(|row| row.live && parents.contains(&row.parent) && !found.contains(&row.pid))
            .map(|row| row.pid)
            .collect();
        if parents.is_empty() {
            break;
        }
        for pid in &parents {
            signal_pid(*pid, libc::SIGSTOP);
        }
        found.extend(&parents);
    }
    for signal in [libc::SIGTERM, libc::SIGCONT] {
        for pid in &found {
            signal_pid(*pid, signal);
        }
    }
}

/// Stop a foreground child that is over its limit.
fn stop_at_deadline(
    child: &mut OwnedChild,
    limit: &Limit,
    tick: &mut dyn FnMut(bool) -> std::io::Result<()>,
    policy: ForegroundLeasePolicy,
    report: &mut dyn FnMut(&std::io::Error),
) -> std::io::Result<SessionEnd> {
    let trusted = policy == ForegroundLeasePolicy::TrustLeader;
    if trusted && child.reaped_status().is_none() {
        end_descendants(child.child().id());
    }
    let mut stopped = child.stop_with_tick_outcome(libc::SIGTERM, tick);
    if trusted && stopped.status.as_ref().is_err_and(is_lease_failure) {
        if let Some(status) = child.reaped_status() {
            // The child is gone and only one that ignored the signal is not.
            child.disarm();
            stopped.status = Ok(status);
        }
    }
    let deferred_error = stopped.tick_error.or_else(|| tick(true).err());
    decide_after_cleanup_reported(
        stopped.status,
        limit,
        deferred_error,
        |_| SessionEnd::TimedOut,
        report,
    )
}

fn supervise_foreground(
    command: Command,
    mut limit: Limit,
    mut tick: impl FnMut(bool) -> std::io::Result<()>,
    policy: ForegroundLeasePolicy,
    mut report: impl FnMut(&std::io::Error),
) -> std::io::Result<SessionEnd> {
    let mut child = match spawn_owned_child(command)? {
        OwnedLaunch::Live(child) => child,
        OwnedLaunch::Cancelled(signal) => return Ok(SessionEnd::Interrupted(signal)),
    };
    loop {
        if let Some(signal) = received_signal() {
            let stopped = child.stop_with_tick_outcome(libc::SIGTERM, &mut tick);
            let _ = tick(true);
            return Ok(end_after_cleanup_reported(
                stopped.status,
                SessionEnd::Interrupted(signal),
                &mut report,
            ));
        }
        if limit.ends(child.child().id()) {
            return stop_at_deadline(&mut child, &limit, &mut tick, policy, &mut report);
        }
        match child.try_wait_with_tick(&mut tick) {
            Ok(Some(status)) => {
                child.disarm();
                return decide_after_cleanup_reported(
                    Ok(status),
                    &limit,
                    tick(true).err(),
                    SessionEnd::Exited,
                    &mut report,
                );
            }
            Ok(None) if limit.ends(child.child().id()) => {
                return stop_at_deadline(&mut child, &limit, &mut tick, policy, &mut report);
            }
            Ok(None) => {}
            Err(error) => {
                let lease_failure = is_lease_failure(&error);
                let stopped = child.stop_with_tick_outcome(libc::SIGTERM, &mut tick);
                let final_error = tick(true).err();
                // Passthrough trust: the leader already exited with a
                // known status and only the lease proof failed — on
                // normal completion (no signal) report the leader like
                // the shell instead of 125, also when the deadline passed
                // while its lease was being proven: it ended in time.
                // Cancellation and the Strict provider policy keep the
                // fail-closed outcome below.
                if matches!(policy, ForegroundLeasePolicy::TrustLeader)
                    && lease_failure
                    && received_signal().is_none()
                {
                    if let Some(status) = child.reaped_status() {
                        let failure = error
                            .into_inner()
                            .expect("typed foreground lease failure")
                            .downcast::<ForegroundLeaseFailure>()
                            .expect("foreground lease evidence");
                        // Trust covers benign daemon lifetime only. It cannot
                        // turn a known capture/delivery failure into success.
                        return failure
                            .drain_error
                            .or(final_error)
                            .map_or(Ok(SessionEnd::Exited(status)), Err);
                    }
                }
                // The reaped fast path only does a zero-time recheck. Keep the
                // first proof's duration and socket error rather than replacing
                // that evidence with the recheck's generic timeout.
                let mut deferred = Some(error);
                let cleanup = if lease_failure && stopped.status.is_err() {
                    Err(deferred.take().expect("initial lease failure"))
                } else {
                    stopped.status
                };
                return decide_after_cleanup_reported(
                    cleanup,
                    &limit,
                    deferred,
                    |_| SessionEnd::CleanupIncomplete,
                    &mut report,
                );
            }
        }
        // Observe an already-published exit before interpreting another live
        // event. In particular, a capable provider can leave a complete JSONL
        // prompt queued and then exit with 128+signal; consuming that prompt
        // first could acknowledge and release work after cancellation. The
        // poll covers only output read before it, so a tick that interprets
        // events must defer what it reads to a later tick.
        if let Err(error) = tick(false) {
            // The provider owns descendants that Dot cannot safely
            // group-signal in the caller's foreground session. Give it TERM
            // even when output delivery failed, and keep draining during the
            // grace period so its cleanup cannot deadlock behind a full pipe.
            let stopped = child.stop_with_tick_outcome(libc::SIGTERM, &mut tick);
            let _ = tick(true);
            return decide_after_cleanup_reported(
                stopped.status,
                &limit,
                Some(error),
                |_| SessionEnd::CleanupIncomplete,
                &mut report,
            );
        }
        if let Some(signal) = received_signal() {
            let stopped = child.stop_with_tick_outcome(libc::SIGTERM, &mut tick);
            let _ = tick(true);
            return Ok(end_after_cleanup_reported(
                stopped.status,
                SessionEnd::Interrupted(signal),
                &mut report,
            ));
        }
        if limit.ends(child.child().id()) {
            return stop_at_deadline(&mut child, &limit, &mut tick, policy, &mut report);
        }
        reap_orphans();
        // One-millisecond exit polling, matching the session supervisor:
        // short foreground commands otherwise overshoot every reap.
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Evidence captured from the retained foreground child, never by inspecting
/// its numeric PID after reap (that PID may already belong to another process).
#[derive(Debug)]
struct ForegroundLeaseFailure {
    leader: u32,
    status: Option<std::process::ExitStatus>,
    elapsed: Duration,
    cause: std::io::Error,
    drain_error: Option<std::io::Error>,
}

impl std::fmt::Display for ForegroundLeaseFailure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "foreground lease verification failed (original leader PID {}, ",
            self.leader
        )?;
        match self.status {
            Some(status) => write!(out, "reaped status {status}, ")?,
            None => write!(out, "leader status unavailable, ")?,
        }
        write!(
            out,
            "waited {}ms): {}",
            self.elapsed.as_millis(),
            self.cause
        )?;
        if let Some(error) = &self.drain_error {
            write!(out, "; output draining also failed: {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ForegroundLeaseFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

struct OwnedChild {
    child: Option<Child>,
    registration: Option<StatusChildRegistration>,
    lease: Option<SessionLease>,
    /// Exit status once `try_wait` has reaped the child. The numeric
    /// PID is free from that point (std caches the status for later
    /// `try_wait` calls), so every later path must send NO signals
    /// and issue NO kill — any of them could address an unrelated
    /// process that recycled the PID.
    reaped: Option<std::process::ExitStatus>,
}

impl OwnedChild {
    #[cfg(test)]
    fn new(child: Child) -> Self {
        let registration = StatusChildRegistration::new(child.id());
        Self::from_registered(child, registration)
    }

    #[cfg(test)]
    fn from_registered(child: Child, registration: StatusChildRegistration) -> Self {
        Self {
            child: Some(child),
            registration: Some(registration),
            lease: None,
            reaped: None,
        }
    }

    fn from_registered_with_lease(
        child: Child,
        registration: StatusChildRegistration,
        lease: SessionLease,
    ) -> Self {
        Self {
            child: Some(child),
            registration: Some(registration),
            lease: Some(lease),
            reaped: None,
        }
    }

    fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("owned child")
    }

    fn reaped_status(&self) -> Option<std::process::ExitStatus> {
        self.reaped
    }

    fn try_wait_with_tick(
        &mut self,
        tick: &mut dyn FnMut(bool) -> std::io::Result<()>,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        if let Some(status) = self.reaped {
            // Already reaped: the PID has been free since the reap,
            // so only re-prove the lease here — never signal (the
            // stop path's reaped fast path owns that invariant).
            self.prove_lease_closed(tick)?;
            return Ok(Some(status));
        }
        let status = self.child().try_wait()?;
        if status.is_some() {
            // std `try_wait` reaps on success: record it before the
            // lease poll, during which the PID stays free.
            self.reaped = status;
            self.prove_lease_closed(tick)?;
        }
        Ok(status)
    }

    /// Keep servicing capture backpressure after reap. Every tick is drain-only:
    /// a provider may have queued a prompt before exiting with 128+signal, so
    /// interpreting or acknowledging events here could restart cancelled work.
    fn prove_lease_closed(
        &mut self,
        tick: &mut dyn FnMut(bool) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if self.lease.is_none() {
            return Ok(());
        }
        let started = Instant::now();
        let deadline = cleanup_deadline();
        let mut tick_error = None;
        loop {
            match self.lease.as_mut().expect("foreground lease").closed() {
                Ok(true) => return tick_error.map_or(Ok(()), Err),
                Err(error) => return Err(self.lease_error(started, error, tick_error)),
                Ok(false) => {}
            }
            // Continue bounded draining even after a delivery or capture-limit
            // error. The provider callback switches to discard-only mode, so a
            // failed sink cannot hold its writers open until this deadline.
            if let Err(error) = tick(true) {
                if tick_error.is_none() {
                    tick_error = Some(error);
                }
            }
            let now = Instant::now();
            if now >= deadline {
                // The final drain may have just let the last writer exit.
                return match self.lease.as_mut().expect("foreground lease").closed() {
                    Ok(true) => tick_error.map_or(Ok(()), Err),
                    Err(error) => Err(self.lease_error(started, error, tick_error)),
                    Ok(false) => {
                        Err(self.lease_error(started, Self::open_lease_error(), tick_error))
                    }
                };
            }
            std::thread::sleep(
                Duration::from_millis(1).min(deadline.saturating_duration_since(now)),
            );
        }
    }

    fn open_lease_error() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "foreground subprocess descendants retained their lifetime lease",
        )
    }

    fn lease_error(
        &self,
        started: Instant,
        cause: std::io::Error,
        drain_error: Option<std::io::Error>,
    ) -> std::io::Error {
        std::io::Error::new(
            cause.kind(),
            ForegroundLeaseFailure {
                leader: self.child.as_ref().expect("retained child").id(),
                status: self.reaped,
                elapsed: started.elapsed(),
                cause,
                drain_error,
            },
        )
    }

    fn disarm(&mut self) {
        self.child.take();
        self.registration.take();
        self.lease.take();
    }

    #[cfg(test)]
    fn stop_with_tick(
        &mut self,
        signal: i32,
        tick: &mut dyn FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<std::process::ExitStatus> {
        self.stop_with_tick_outcome(signal, &mut |_| tick())
            .into_result()
    }

    fn stop_with_tick_outcome(
        &mut self,
        signal: i32,
        tick: &mut dyn FnMut(bool) -> std::io::Result<()>,
    ) -> StopOutcome {
        if let Some(status) = self.reaped {
            // Already reaped: the numeric PID has been free since
            // `try_wait` observed the exit, so this path sends NO
            // signals and issues NO kill — any of them could strike
            // an unrelated recycled PID (proven by strace: the old
            // code signaled the freed PID twice, both ESRCH). The
            // caller just ran a full-deadline lease poll, so one
            // non-blocking recheck catches a just-closed race; the
            // outcome reports the lease proof directly.
            let started = Instant::now();
            let lease_closed = match self.lease.as_mut() {
                None => Ok(true),
                Some(lease) => lease.closed(),
            };
            let outcome = match lease_closed {
                Ok(true) => Ok(status),
                Ok(false) => Err(self.lease_error(started, Self::open_lease_error(), None)),
                Err(error) => Err(self.lease_error(started, error, None)),
            };
            self.disarm();
            return StopOutcome {
                status: outcome,
                tick_error: None,
            };
        }
        let pid = self.child().id();
        // Drain before signaling: a provider blocked writing to a full
        // capture socket cannot run its TERM handler until the socket
        // moves, so the signal would pend behind output backpressure
        // (notably on macOS, where small socket buffers fill fast).
        // Best-effort unblock; errors are observed on the grace ticks.
        for _ in 0..4 {
            let _ = tick(false);
        }
        signal_pid(pid, signal);
        if signal != libc::SIGKILL {
            // A stopped cooperative provider cannot run its TERM handler until
            // resumed. The child is unreaped here (the reaped fast path
            // above returned already), so its zombie-or-live PID cannot
            // be reused and the follow-up signal addresses the same
            // identity.
            signal_pid(pid, libc::SIGCONT);
        }
        let deadline =
            Instant::now() + Duration::from_millis(GRACE_ATTEMPTS as u64 * GRACE_INTERVAL_MS);
        let mut tick_error = None;
        loop {
            match self.try_wait_with_tick(tick) {
                Err(error) => {
                    return StopOutcome {
                        status: Err(error),
                        tick_error,
                    };
                }
                Ok(Some(status)) => {
                    self.disarm();
                    return StopOutcome {
                        status: Ok(status),
                        tick_error,
                    };
                }
                Ok(None) if signal == libc::SIGKILL || Instant::now() >= deadline => break,
                Ok(None) => {
                    // Drain several bounded chunks per grace quantum, like
                    // the session-stop loop: one small drain per sleep can
                    // make a cooperative TERM handler hit the grace
                    // deadline merely because it is flushing output
                    // (notably on macOS, where small socket buffers and
                    // loaded-timer oversleep compound).
                    for _ in 0..4 {
                        if let Err(error) = tick(false) {
                            // Retain the first delivery failure but continue
                            // teardown. Later ticks may still drain bytes from the
                            // child-facing socket even when its external sink is
                            // permanently closed.
                            if tick_error.is_none() {
                                tick_error = Some(error);
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(GRACE_INTERVAL_MS));
                }
            }
        }
        let _ = self.child().kill();
        let mut status = wait_child_until(self.child(), cleanup_deadline());
        if status.is_ok() {
            // wait_child_until reaps too: publish that fact before polling
            // or any fallback can ever address this now-reusable PID.
            self.reaped = status.as_ref().ok().copied();
            if let Err(error) = self.prove_lease_closed(tick) {
                status = Err(error);
            }
        }
        self.disarm();
        StopOutcome { status, tick_error }
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        // A reaped child is never signaled: its PID is free, and its
        // cached status needs no reaping. (All reaping paths disarm
        // first, so this guard is defense-in-depth for future ones;
        // current std also short-circuits kill-after-reap, but that
        // is a toolchain behavior, not a contract.)
        if self.reaped.is_none() {
            if let Some(child) = &mut self.child {
                let _ = child.kill();
                let _ = wait_child_until(child, cleanup_deadline());
            }
        }
        self.registration.take();
        self.lease.take();
    }
}

pub(crate) struct OwnedSession {
    child: Option<Child>,
    lease: SessionLease,
    linger: LingerPolicy,
}

/// Drain already-exited members of a group-killed session without
/// registry validation or host-wide discovery. Runs after an optimistic
/// group kill whose lease already verified closed, so every victim is
/// a known-dead zombie; zombies keep their process group alive, which
/// pins the pgid against reuse while any victim still waits, and every
/// waitable member is ours by construction.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn drain_retained_group_zombies(pgid: u32) {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: P_PGID names the retained group; WNOWAIT keeps each
        // status until waitpid below consumes that exact PID.
        let waited = unsafe {
            libc::waitid(
                libc::P_PGID,
                pgid,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if waited != 0 {
            return;
        }
        // SAFETY: a successful waitid initialized the siginfo union, and
        // si_pid is the documented discriminator (the same pattern
        // `wait_member` uses).
        let pid = unsafe { info.si_pid() };
        if pid <= 0 {
            return;
        }
        // The members can also be reaped by another thread ([`reap_orphans`]),
        // and with the last one the number of the group is free again.
        if is_registered_session_leader(pid as u32) || is_registered_status_child(pid as u32) {
            return;
        }
        let mut status = 0;
        // SAFETY: WNOWAIT retained this exact group member and WNOHANG
        // consumes only its currently-waitable status, never blocking.
        unsafe {
            libc::waitpid(pid, &mut status, libc::WNOHANG);
        }
    }
}

/// Determine whether an exited session leader may have left live members
/// behind that only full descendant discovery can classify, never with a
/// signal.
///
/// A group-scoped `waitid` cannot prove this: under `WSTOPPED`-only options
/// `ECHILD` matches neither the retained zombie leader nor any live
/// unstopped child (verified by strace: `setsid` runs at spawn, yet the
/// query on the leader's own pgid still returns `ECHILD`), and members
/// that moved to another group escape group-scoped queries by design.
/// Treating that `ECHILD` as proof of absence skipped discovery for real
/// survivors, so the probe verifies the session directly instead.
///
/// Soundness: every spawned session owns its session ID, so a live process
/// in the leader's session is a genuine survivor however it moved between
/// groups. Sibling sessions own theirs, foreign direct children live in
/// ours, and nested owned sessions isolate theirs, so none of them can
/// trigger. The retained zombie leader never matches `live`.
///
/// Cost: one bounded walk of the process list per strict stop, which reads the
/// stat files of the session only. Detached leaf tools
/// (the thousands of git invocations per update) bypass this probe
/// entirely, so only the rare strict stops pay for it.
///
/// Known limit (risk-accepted, pinned by
/// `four_step_session_escape_is_a_documented_known_limit`): a
/// descendant that double-forks past an exited parent, setsids out
/// of the leader's session, closes every inherited fd, and execs
/// with a scrubbed environment is invisible to this probe (no
/// session member, no lease holder, no boundary marker) — the fast
/// path below then reports success with a live survivor. That
/// escapee is indistinguishable from a legitimate isolated process:
/// killing unprovable adoptees would risk foreign kills in embedded
/// mode, and any direct-child census false-positives on test
/// fixtures and breaks suite isolation (fresh-review-B P2-3 dilemma
/// analysis). Impact stays bounded: a same-uid stray holding no
/// fds, locks, or pipes, from an attacker that already had code
/// execution.
/// Error-path-only probe explaining why a process snapshot is unavailable.
///
/// Samples a bounded slice of the process table plus the fallback helper's
/// presence so a failed verification names its cause instead of reporting a
/// bare failure. No spawns, no sleeps, no retries: the diagnostic itself
/// must never stall teardown.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn snapshot_failure_hint() -> String {
    let mut readable = 0u32;
    let mut denied = 0u32;
    let mut missing = 0u32;
    let mut unparsable = 0u32;
    let entries = match std::fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(error) => return format!("cannot list /proc: {error}"),
    };
    for entry in entries.flatten().take(128) {
        let name = entry.file_name();
        let Some(text) = name.to_str() else {
            continue;
        };
        let Ok(pid) = text.parse::<u32>() else {
            continue;
        };
        match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => {
                if parse_proc_process(pid, &stat).is_some() {
                    readable += 1;
                } else {
                    unparsable += 1;
                }
            }
            Err(error) if proc_process_vanished(&error) => missing += 1,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                denied += 1;
            }
            Err(_) => missing += 1,
        }
    }
    #[cfg(target_os = "android")]
    let ps = "/system/bin/ps";
    #[cfg(not(target_os = "android"))]
    let ps = "/bin/ps";
    format!(
        "procfs sample: {readable} readable, {denied} denied, {missing} vanished, {unparsable} unparsable; {ps}: {}",
        if Path::new(ps).exists() {
            "present"
        } else {
            "missing"
        }
    )
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn normal_completion_needs_discovery(leader: u32, deadline: Instant) -> std::io::Result<bool> {
    let raw = libc::pid_t::try_from(leader)
        .map_err(|_| std::io::Error::other("session leader PID does not fit pid_t"))?;
    // SAFETY: getsid takes a PID and no pointers; the retained zombie
    // leader still has a session to report.
    let session = unsafe { libc::getsid(raw) };
    if session <= 0 {
        return Err(std::io::Error::last_os_error());
    }
    let session = session as u32;
    let processes = session_snapshot(session, deadline).ok_or_else(|| {
        std::io::Error::other(format!(
            "could not verify the completed session ({})",
            snapshot_failure_hint()
        ))
    })?;
    Ok(processes
        .iter()
        .any(|process| process.live && process.session == session))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn normal_completion_needs_discovery(_leader: u32, _deadline: Instant) -> std::io::Result<bool> {
    // Portable Unix lacks the session-snapshot proof. Take the full
    // discovery path rather than certifying absence from a closed
    // cooperative lease alone.
    Ok(true)
}

/// Split live same-session probe rows into retained-group victims (which
/// the group SIGKILL covered) and moved-group survivors (which it cannot
/// have). Returns the retained victims plus whether any moved survivor is
/// still live.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn partition_session_members(
    processes: &[ProcessInfo],
    session: u32,
    leader: u32,
) -> (Vec<&ProcessInfo>, bool) {
    let mut retained = Vec::new();
    let mut moved = false;
    for process in processes {
        if !process.live || process.session != session {
            continue;
        }
        if process.group == leader {
            retained.push(process);
        } else {
            moved = true;
        }
    }
    (retained, moved)
}

/// Whether a probed session member is gone: vanished, zombie, or
/// PID-reused (the kernel start tick pins the probed identity, so a
/// different tick means the original died). A direct `/proc` read, never
/// a host-wide snapshot. An unreadable-but-present member reads as live:
/// a failed read is not proof of exit, so it fails closed toward full
/// discovery.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn retained_member_dead(member: &ProcessInfo) -> bool {
    match linux_process_info_result(member.pid) {
        Ok(None) => true,
        Ok(Some(current)) => !current.live || current.identity.start != member.identity.start,
        Err(_) => false,
    }
}

/// Bounded snapshot-free wait for probed retained-group victims to die.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn wait_retained_members_dead(members: &[&ProcessInfo], deadline: Instant) -> bool {
    poll_until(deadline, || {
        Ok(members
            .iter()
            .all(|member| retained_member_dead(member))
            .then_some(()))
    })
    .is_ok()
}

/// Resolve a retained-group SIGKILL, with two session snapshots and no
/// host-wide discovery loop, whether or not its lease closed during the
/// bounded kill verify. Returns true when every same-session member is
/// confirmed dead and the lease is closed (the drain may take the fast
/// path); false means full discovery is still required.
///
/// Soundness: the group SIGKILL covers every member still in the
/// retained group, but fatal delivery is asynchronous — a victim can
/// fork after the kill and before its death, and the child starts clean
/// (no pending SIGKILL) in the retained group, invisible to a wait over
/// the probed members alone. So the first snapshot only enumerates the
/// victims (a live moved-group row, which the kill cannot have covered,
/// falls back immediately); the direct PID wait confirms each victim
/// dead; and a confirming snapshot must then show no live same-session
/// member at all — the same two-pass standard as `sessions_stably_empty`
/// — before the lease re-check takes the fast path. An out-of-session
/// holder the snapshots cannot see is exposed by the lease re-check and
/// falls back to full discovery, as does a victim that outlives the
/// bounded direct wait or any unreadable member (failed reads are live).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn verify_retained_group_kill(leader: u32, lease: &mut SessionLease, deadline: Instant) -> bool {
    #[cfg(test)]
    RETAINED_GROUP_KILL_VERIFIES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let raw = match libc::pid_t::try_from(leader) {
        Ok(raw) => raw,
        Err(_) => return false,
    };
    // SAFETY: getsid takes a PID and no pointers; the retained zombie
    // leader still has a session to report.
    let session = unsafe { libc::getsid(raw) };
    if session <= 0 {
        return false;
    }
    let session = session as u32;
    let Some(processes) = session_snapshot(session, deadline) else {
        return false;
    };
    let (retained, moved) = partition_session_members(&processes, session, leader);
    if moved {
        return false;
    }
    if !wait_retained_members_dead(&retained, deadline) {
        return false;
    }
    // Confirming pass: children forked after the kill (or members that
    // rejoined the retained group since) are live here and force the
    // full discovery path; only a second clean pass plus a closed lease
    // proves the kill absorbed every holder.
    let Some(processes) = session_snapshot(session, deadline) else {
        return false;
    };
    if processes
        .iter()
        .any(|process| process.live && process.session == session)
    {
        return false;
    }
    lease.closed().unwrap_or(false)
}

impl OwnedSession {
    pub(crate) fn child(&self) -> &Child {
        self.child.as_ref().expect("owned session child")
    }

    pub(crate) fn exited(&self) -> std::io::Result<bool> {
        exited(self.child())
    }

    pub(crate) fn stop(&mut self, signal: i32) -> std::io::Result<std::process::ExitStatus> {
        let outcome = self.stop_with_tick_outcome(signal, true, &mut || Ok(()));
        if outcome.status.is_err() {
            CLEANUP_INCOMPLETE.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        outcome.into_result()
    }

    fn stop_with_tick_outcome(
        &mut self,
        signal: i32,
        completion_proven: bool,
        tick: &mut dyn FnMut() -> std::io::Result<()>,
    ) -> StopOutcome {
        let child = self.child.as_mut().expect("owned session child");
        let leader_exited = match exited(child) {
            Ok(exited) => exited,
            Err(error) => {
                return StopOutcome {
                    status: Err(error),
                    tick_error: None,
                };
            }
        };
        // Detach policy: a proven, exited leader with no cancellation
        // returns immediately even with an open lease, leaving live
        // fire-and-forget holders running detached (already-dead adoptees
        // are still collected below, and later sessions opportunistically
        // reap the rest). Anything else stays strict.
        let detach_completion = completion_proven
            && leader_exited
            && matches!(self.linger, LingerPolicy::Detach)
            && received_signal().is_none();
        // Only the Linux/Android fast path drains group-kill victims
        // directly; portable builds take the same tuple through the full
        // path below without reading the flag.
        #[cfg_attr(
            not(any(target_os = "linux", target_os = "android")),
            allow(unused_variables)
        )]
        let (lease_closed, group_killed) = if completion_proven && leader_exited {
            // Check once first: a closed lease takes the fast path with no
            // signals at all. An open lease means a live descendant past
            // the drain, usually a fire-and-forget helper lingering with
            // TERM blocked in startup; kill the retained group so it exits
            // promptly instead of being waited out, then wait briefly for
            // the lease. On Linux/Android the retained-group verify below
            // resolves every group kill without discovery, whether or not
            // the lease closed; only a moved-group survivor takes the full
            // discovery path. Detach skips all of that.
            match self.lease.closed() {
                Ok(true) => (true, false),
                _ if detach_completion => (false, false),
                _ => {
                    let _ = signal_group_result(child.id(), libc::SIGKILL);
                    (kill_verify_closed(&mut self.lease), true)
                }
            }
        } else {
            match self.lease.closed() {
                Ok(closed) => (closed, false),
                Err(error) => {
                    return StopOutcome {
                        status: Err(error),
                        tick_error: None,
                    };
                }
            }
        };
        // Every group kill resolves through the bounded verify: two session
        // snapshots (enumerate + confirm) plus snapshot-free direct polls
        // instead of the full discovery loop. A lease still open past the
        // kill verify is usually a slow death on a loaded host, not a
        // moved-group survivor. A lease that already closed does not prove
        // the victims are gone either: a SIGKILLed task closes its files
        // (and so the lease) before it becomes a zombie, so a single probe
        // can still see it live on a starved host and fall back to full
        // discovery. The verify waits for each victim directly instead.
        // From here `lease_closed` means "may take the fast path": a failed
        // verify clears it even for a lease that did close, sending the
        // session to full discovery.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let (lease_closed, group_kill_verified) =
            if completion_proven && leader_exited && group_killed && !detach_completion {
                let verified = verify_retained_group_kill(
                    child.id(),
                    &mut self.lease,
                    completion_snapshot_deadline(),
                );
                (verified, verified)
            } else {
                (lease_closed, false)
            };
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let group_kill_verified = false;
        // A closed lease is not proof that no descendant survives: a
        // descendant can intentionally close every inherited descriptor.
        // On Linux the session-snapshot probe below verifies directly;
        // portable platforms always take the full fail-closed discovery
        // path. A verified group kill already proved membership directly
        // and skips the second probe.
        let same_group_member = if completion_proven
            && leader_exited
            && lease_closed
            && !detach_completion
            && !group_kill_verified
        {
            match normal_completion_needs_discovery(child.id(), completion_snapshot_deadline()) {
                Ok(present) => present,
                Err(error) => {
                    return StopOutcome {
                        status: Err(error),
                        tick_error: None,
                    };
                }
            }
        } else {
            false
        };
        if completion_proven
            && leader_exited
            && (lease_closed || detach_completion)
            && !same_group_member
        {
            // Blocking reap: the leader is an already-observed retained
            // zombie, so this releases it immediately with no polling
            // quantum. A concurrent cancellation is observed by the caller,
            // which owns the teardown decision. A fully escaped
            // descendant (double-fork + setsid + close-all +
            // env-scrubbed exec) survives this path by design — see the
            // known-limit note on `normal_completion_needs_discovery`.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let leader = child.id();
            // The reassignment below is Linux/Android-only; macOS only moves
            // the initial value into the outcome.
            #[allow(unused_mut)]
            let mut status = child.wait();
            // A group kill leaves known-dead members whose status the
            // registry-validated sweep below cannot consume once the
            // leader's registration is gone, so drain them directly. The
            // victims verified dead above, and a zombie keeps its process
            // group alive, so the pgid cannot be reused while any victim
            // still waits; the drain only ever observes our own dead.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if group_killed {
                drain_retained_group_zombies(leader);
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if status.is_ok() {
                if let Err(error) = reap_ready_adopted_zombies(cleanup_deadline()) {
                    status = Err(error);
                }
            }
            self.child.take();
            return StopOutcome {
                status,
                tick_error: None,
            };
        }
        // The full session cleanup path owns cooperative delivery. Keeping the
        // initial signal there avoids signaling an unchanged handler once here
        // and again after descendant discovery.
        let mut result = stop_session_outcome(child, signal, tick);
        if result.status.is_err() {
            // `stop_session` can fail while discovering descendants or
            // reaping the leader. Do not let taking the guard's child turn
            // that observation failure into an unowned live process.
            let _ = child.kill();
            let _ = wait_child_until(child, cleanup_deadline());
        }
        self.child.take();
        let lease = self.lease.await_closed(cleanup_deadline());
        if let (Ok(_), Err(error)) = (&result.status, lease) {
            result.status = Err(lease_failure(&error));
        }
        result
    }
}

/// Fork attempts under transient resource pressure (Darwin reports
/// `EAGAIN` when parallel suites and per-observe `ps` snapshots
/// contend; descriptor exhaustion reports `EMFILE`/`ENFILE` the same
/// way). Bounded like the capture backpressure retries so a launch
/// stall always returns to the supervisor for signal checks.
const SPAWN_EAGAIN_RETRIES: u32 = 100;

/// Whether a spawn failure is transient resource pressure worth one
/// more attempt. A failed spawn never runs the command, so retrying
/// is safe for every caller, idempotent or not.
fn spawn_retryable(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    matches!(
        error.raw_os_error(),
        Some(code) if code == libc::EMFILE || code == libc::ENFILE
    )
}

/// Spawn with transient-pressure retries. A failed fork never
/// reaches the pre-exec barrier, so the registrar still awaits its
/// single handshake and each attempt is independent. Only
/// resource-pressure retries; every other spawn error (missing
/// binary, denied exec) fails immediately like before.
///
/// Each attempt has the fork pass for itself, so the others can go on while
/// this one waits for resources.
fn spawn_with_eagain_retry(
    command: &mut std::process::Command,
    pass: &LaunchPass,
) -> std::io::Result<std::process::Child> {
    let mut eagain_retries = 0;
    loop {
        pass.take();
        let spawned = command.spawn();
        pass.give_back();
        match spawned {
            Err(error) if spawn_retryable(&error) && eagain_retries < SPAWN_EAGAIN_RETRIES => {
                eagain_retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            outcome => {
                return outcome;
            }
        }
    }
}

/// An errno returned after the owned pre-exec authorization completed. Keep
/// this distinct from a supervisor setup failure with the same errno.
#[derive(Debug)]
struct TargetExecFailure(std::io::Error);

impl std::fmt::Display for TargetExecFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for TargetExecFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Conventional shell status only for a proven target-exec failure, never an
/// internal allocation, registration, signal, or teardown failure.
pub(crate) fn target_exec_status(error: &std::io::Error) -> Option<i32> {
    let failure = error.get_ref()?.downcast_ref::<TargetExecFailure>()?;
    match failure.0.raw_os_error() {
        Some(libc::ENOENT) => Some(127),
        Some(libc::EACCES | libc::ENOEXEC) => Some(126),
        _ => None,
    }
}

#[cfg(test)]
mod target_exec_boundary_tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    fn rejected_pre_exec(errno: i32) {
        let _signals = Signals::install().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 91"]);
        // SAFETY: this callback only returns the injected child setup errno.
        unsafe {
            command.pre_exec(move || Err(std::io::Error::from_raw_os_error(errno)));
        }
        let error = match spawn_owned_session(command) {
            Err(error) => error,
            Ok(_) => panic!("injected pre-exec failure launched the target"),
        };
        assert_eq!(error.raw_os_error(), Some(errno));
        assert_eq!(target_exec_status(&error), None);
    }

    #[test]
    fn pre_exec_eacces_is_setup_failure_not_a_nonexecutable_target() {
        rejected_pre_exec(libc::EACCES);
    }

    #[test]
    fn pre_exec_enoent_is_setup_failure_not_a_missing_target() {
        rejected_pre_exec(libc::ENOENT);
    }

    #[test]
    fn authorized_exec_enoent_is_a_missing_target() {
        let _signals = Signals::install().unwrap();
        let error = match spawn_owned_session(Command::new("/unavailable/dot-bounded-target")) {
            Err(error) => error,
            Ok(_) => panic!("missing executable launched"),
        };
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(target_exec_status(&error), Some(127));
    }
}

/// Pick the error that started a failed owned launch.
///
/// The two sides of the pre-exec handshake fail in cascade. A child that
/// fails before its PID write (std's stdio `dup2`, `setsid`, the lease
/// descriptor setup, or a caller's own pre-exec step) exits, and the
/// registrar then reads EOF. A registrar that fails first answers with a
/// refusal, and the child then reports `ECANCELED`. Returning the
/// registrar's EOF would replace the child's real errno with "failed to
/// fill whole buffer", so the spawn error wins in that case only.
fn originating_launch_error(registrar: std::io::Error, spawn: std::io::Error) -> std::io::Error {
    if registrar.kind() == std::io::ErrorKind::UnexpectedEof {
        spawn
    } else {
        registrar
    }
}

/// Reap a child that `spawn` returned although its launch handshake failed,
/// and pick the error that names the failure.
///
/// `Command::spawn` takes the closing of its exec-status pipe for a
/// successful exec, but a child that dies before its PID write (a signal,
/// or a crash in the platform's fork-child handlers) closes that pipe too.
/// The launch then comes back live while the registrar reads EOF, and
/// "failed to fill whole buffer" names neither cause. EOF means every copy
/// of the child's handshake end is closed, and an unauthorized child cannot
/// have exec'd, so the child is already exiting: wait for it before any
/// kill so the report carries its own status rather than ours. A registrar
/// that failed any other way keeps its error, and the child is stopped.
fn abandoned_launch_error(registrar: std::io::Error, child: &mut Child) -> std::io::Error {
    if registrar.kind() != std::io::ErrorKind::UnexpectedEof {
        let _ = child.kill();
        let _ = wait_child_until(child, cleanup_deadline());
        return registrar;
    }
    let status = match wait_child_until(child, cleanup_deadline()) {
        Ok(status) => status.to_string(),
        Err(error) => {
            let _ = child.kill();
            let _ = wait_child_until(child, cleanup_deadline());
            format!("no status: {error}")
        }
    };
    std::io::Error::other(format!(
        "launched child ended before its handshake ({status})"
    ))
}

/// Atomically authorize, launch, and register an isolated child session.
/// A pre-latched signal returns `None`; a signal pending on the spawning thread
/// is released only after the child and its transitive ownership marker are
/// retained. The barrier is thread-local and never serializes parallel starts;
/// only the forks themselves exclude each other where [`ForkGate`] is needed.
pub(crate) fn spawn_owned_session(
    mut command: Command,
) -> std::io::Result<OwnedLaunch<OwnedSession>> {
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;

    let mut blocked = BlockedLaunchSignals::install()?;
    let launch = StatusChildLaunch::begin();
    if let Some(signal) = received_signal() {
        return Ok(OwnedLaunch::Cancelled(signal));
    }
    isolate(&mut command);
    let mut lease = SessionLease::install(&mut command)?;
    let (mut ready_parent, ready_child) = internal_stream_pair()?;
    let (mut authorize_parent, authorize_child) = internal_stream_pair()?;
    let ready_fd = ready_child.as_raw_fd();
    let authorize_fd = authorize_child.as_raw_fd();
    let ready_parent_fd = ready_parent.as_raw_fd();
    let authorize_parent_fd = authorize_parent.as_raw_fd();
    let previous = blocked.previous();
    // SAFETY: the callback uses only async-signal-safe libc operations. The
    // parent-side registrar supplies one decision byte while Command::spawn is
    // waiting for exec, avoiding a post-fork ownership gap.
    unsafe {
        command.pre_exec(move || {
            // The child must not retain copies of the registrar's endpoints:
            // if that thread fails, EOF on the authorization reader is the
            // fail-closed release from this pre-exec barrier.
            libc::close(ready_parent_fd);
            libc::close(authorize_parent_fd);
            let pid = libc::getpid() as u32;
            let bytes = pid.to_ne_bytes();
            let mut written = 0usize;
            while written < bytes.len() {
                let count = libc::write(
                    ready_fd,
                    bytes[written..].as_ptr().cast(),
                    bytes.len() - written,
                );
                if count < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                written += count as usize;
            }
            libc::close(ready_fd);
            let mut decision = 0u8;
            loop {
                let count = libc::read(authorize_fd, (&mut decision as *mut u8).cast(), 1);
                if count == 1 {
                    break;
                }
                if count < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                    continue;
                }
                return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
            }
            libc::close(authorize_fd);
            if decision != 1 {
                return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
            }
            reset_child_signal_dispositions()?;
            let error = libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
            if error == 0 {
                Ok(())
            } else {
                Err(std::io::Error::from_raw_os_error(error))
            }
        });
    }
    let boundary = lease.boundary.clone();
    let boundary_control = lease.control_state.clone();
    let registrar_mask = blocked.previous();
    let pass = LaunchPass::default();
    let forked = pass.clone();
    let registrar = std::thread::spawn(move || -> std::io::Result<LaunchDecision<u64>> {
        let mut registered = None;
        let result = (|| {
            // The registrar must be eligible to run the installed handler
            // while the spawning thread and pre-exec child are blocked.
            // SAFETY: `registrar_mask` is the initialized pre-launch mask.
            let error = unsafe {
                libc::pthread_sigmask(libc::SIG_SETMASK, &registrar_mask, std::ptr::null_mut())
            };
            if error != 0 {
                return Err(std::io::Error::from_raw_os_error(error));
            }
            let mut bytes = [0u8; std::mem::size_of::<u32>()];
            let heard = ready_parent.read_exact(&mut bytes);
            forked.give_back();
            heard?;
            let pid = u32::from_ne_bytes(bytes);
            let mut signal = received_signal();
            if signal.is_none() {
                registered = Some((
                    pid,
                    register_session_boundary(pid, &boundary, boundary_control.clone()),
                ));
                if let Some(observed) = received_signal() {
                    unregister_session_boundary(pid, registered.expect("registration").1);
                    registered = None;
                    signal = Some(observed);
                }
            }
            authorize_parent.write_all(&[u8::from(signal.is_none())])?;
            Ok(LaunchDecision {
                pid,
                registration: registered.map(|(_pid, registration)| registration),
                signal,
            })
        })();
        if result.is_err() {
            if let Some((pid, registration)) = registered {
                unregister_session_boundary(pid, registration);
            }
            let _ = authorize_parent.write_all(&[0]);
        }
        result
    });
    let spawned = spawn_with_eagain_retry(&mut command, &pass);
    drop(command);
    drop(ready_child);
    drop(authorize_child);
    let decision = match registrar.join() {
        Ok(Ok(decision)) => decision,
        Ok(Err(error)) => {
            let error = match spawned {
                Ok(mut child) => abandoned_launch_error(error, &mut child),
                Err(spawn_error) => originating_launch_error(error, spawn_error),
            };
            blocked.restore()?;
            return Err(error);
        }
        Err(_) => {
            if let Ok(mut child) = spawned {
                let _ = child.kill();
                let _ = wait_child_until(&mut child, cleanup_deadline());
            }
            blocked.restore()?;
            return Err(std::io::Error::other("session launch registrar panicked"));
        }
    };
    let child = match spawned {
        Ok(child) if decision.signal.is_none() && child.id() == decision.pid => child,
        Ok(mut child) => {
            if let Some(registration) = decision.registration {
                unregister_session_boundary(decision.pid, registration);
            }
            let _ = child.kill();
            let _ = wait_child_until(&mut child, cleanup_deadline());
            blocked.restore()?;
            if let Some(signal) = decision.signal {
                return Ok(OwnedLaunch::Cancelled(signal));
            }
            return Err(std::io::Error::other(
                "session launch authorization did not match its child",
            ));
        }
        Err(error) => {
            let authorized = decision.registration.is_some();
            if let Some(registration) = decision.registration {
                unregister_session_boundary(decision.pid, registration);
            }
            blocked.restore()?;
            if let Some(signal) = decision.signal {
                return Ok(OwnedLaunch::Cancelled(signal));
            }
            // All user-provided pre-exec callbacks, setsid and lease setup
            // preceded the authorization handshake. These particular errnos
            // after authorization therefore identify target exec failure.
            return Err(
                if authorized
                    && matches!(
                        error.raw_os_error(),
                        Some(libc::ENOENT | libc::EACCES | libc::ENOEXEC)
                    )
                {
                    std::io::Error::new(error.kind(), TargetExecFailure(error))
                } else {
                    error
                },
            );
        }
    };
    lease.parent_spawned(
        child.id(),
        decision
            .registration
            .expect("authorized session has a boundary registration"),
    );
    // Command retains configured descriptors after spawn. Release them before
    // cancellation can enter descendant teardown.
    let mut owned = OwnedSession {
        child: Some(child),
        lease,
        linger: LingerPolicy::Strict,
    };
    if let Err(error) = blocked.restore() {
        let _ = owned.stop(libc::SIGKILL);
        return Err(error);
    }
    drop(launch);
    Ok(OwnedLaunch::Live(owned))
}

/// What a `waitid` drain does next after handling one WNOWAIT candidate.
#[cfg(any(target_os = "linux", target_os = "android"))]
enum ReapCandidateOutcome {
    /// Re-observe: the candidate was reaped, vanished, skipped, or lost a race.
    Reobserve,
    /// Re-observe after yielding: the candidate stopped being waitable.
    YieldAndReobserve,
    /// The same unconsumable child was reported twice; the pass is done.
    PassComplete,
}

/// Validate and reap one WNOWAIT-observed candidate. The caller holds the
/// fork-registration lock across the observation and this call, and drops
/// it before acting on the outcome so launches can interleave passes.
/// Identity, parenthood, and live registrations are rechecked here; only
/// consumable direct zombies lose their status.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn reap_observed_candidate(
    pid: u32,
    skipped: &mut std::collections::BTreeSet<ProcessIdentity>,
) -> std::io::Result<ReapCandidateOutcome> {
    use ReapCandidateOutcome::{PassComplete, Reobserve, YieldAndReobserve};
    let Some(process) = linux_process_info(pid) else {
        // A registered owner may have reaped the WNOWAIT candidate after
        // it was selected. Re-observe instead of treating disappearance
        // as authority to act on the numeric PID.
        return Ok(Reobserve);
    };
    if process.parent != std::process::id() {
        return Ok(Reobserve);
    }
    if !reaper_may_consume(&process) {
        // Not ours: a foreign direct zombie, or a retained handle's
        // child another owner will reap. Skipping it here needs no
        // host-wide snapshot: a repeated observation means waitid keeps
        // reporting the same unconsumable child, so the pass is done and
        // any later zombie waits for the next pass.
        if !skipped.insert(process.identity.clone()) {
            return Ok(PassComplete);
        }
        return Ok(Reobserve);
    }
    let mut status = 0;
    // SAFETY: WNOWAIT retained this direct child identity and waitpid with
    // WNOHANG can only reap that exact currently-waitable PID.
    let reaped = unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) };
    if reaped == pid as i32 {
        forget_session_descendant(&process.identity);
        return Ok(Reobserve);
    }
    if reaped == 0 {
        return Ok(YieldAndReobserve);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EINTR) {
        return Ok(Reobserve);
    }
    if error.raw_os_error() == Some(libc::ECHILD) {
        // Another retained pidfd owner may have completed the exact wait
        // after this WNOWAIT observation. Re-observe the child set;
        // losing the race is not evidence of incomplete cleanup.
        return Ok(Reobserve);
    }
    Err(error)
}

/// Whether this process has started all of its children through this module.
static OWNS_EVERY_CHILD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How often a waiting supervisor looks for orphans that have ended.
#[cfg(any(target_os = "linux", target_os = "android"))]
const ORPHAN_REAP_INTERVAL: Duration = Duration::from_millis(250);

#[cfg(any(target_os = "linux", target_os = "android"))]
const ORPHANS_AT_ONCE: usize = 4096;

/// After how many looks in a row that ended at a child with an owner the orphans
/// are searched by number. That takes milliseconds for each thousand processes of
/// the host, so it must stay rare.
#[cfg(any(target_os = "linux", target_os = "android"))]
const LOOKS_BEFORE_SEARCH: u32 = 8;

/// Say that no code outside this module starts a child of this process, which
/// only the entry point of the program can know. [`reap_orphans`] does nothing
/// before that: whoever embeds this crate waits for children that it cannot see.
#[doc(hidden)]
pub fn own_every_child() {
    OWNS_EVERY_CHILD.store(true, std::sync::atomic::Ordering::Release);
}

/// Reap orphans that have ended, while a command is still running.
///
/// [`adopt_descendants`] makes this process the parent of every orphan below it,
/// and the passes after a command only come when it ends. A command that runs
/// for long and leaves many short helpers behind, such as a test suite, would
/// pile them up until the process limit is reached.
///
/// Call this from every loop that waits for a child. It does something only once
/// in [`ORPHAN_REAP_INTERVAL`]. Elsewhere than on Linux orphans go to `init`.
pub(crate) fn reap_orphans() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::sync::atomic::Ordering;
        static STARTED: OnceLock<Instant> = OnceLock::new();
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        // The looks in a row that ended at a child with an owner.
        static BLOCKED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

        if !OWNS_EVERY_CHILD.load(Ordering::Acquire) {
            return;
        }
        let now = STARTED.get_or_init(Instant::now).elapsed().as_millis() as u64;
        let next = NEXT.load(Ordering::Relaxed);
        let later = now + ORPHAN_REAP_INTERVAL.as_millis() as u64;
        // One of the threads that wait side by side does it.
        if now >= next
            && NEXT
                .compare_exchange(next, later, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            // A limit, so that a command that forks all the time cannot keep the
            // supervisor here.
            let mut last = EndedChild::Orphan;
            for _ in 0..ORPHANS_AT_ONCE {
                last = reap_if_orphan(None);
                if last != EndedChild::Orphan {
                    break;
                }
            }
            // The kernel shows the oldest one first, and an owner may take its
            // status late: the output relay does so when `dot` ends, but it
            // stops early if nobody reads the output any more. Any child counts,
            // because the oldest one is another one for each thread.
            match last {
                EndedChild::Orphan | EndedChild::Nothing => BLOCKED.store(0, Ordering::Relaxed),
                EndedChild::Launching => {}
                EndedChild::Owned => {
                    if BLOCKED.fetch_add(1, Ordering::Relaxed) + 1 >= LOOKS_BEFORE_SEARCH {
                        BLOCKED.store(0, Ordering::Relaxed);
                        reap_orphans_by_number();
                    }
                }
            }
        }
    }
}

/// Reap every orphan that has ended by asking for each process of the host.
///
/// It costs a system call for each, so it is only for the case in which the
/// kernel does not show the orphans because of an older child.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn reap_orphans_by_number() {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        if let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            reap_if_orphan(Some(id));
        }
    }
}

/// What [`reap_if_orphan`] found.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndedChild {
    /// It was an orphan and is reaped.
    Orphan,
    /// Someone here waits for it, so it was left alone.
    Owned,
    /// A child is being started, so it cannot be told whose one is.
    Launching,
    /// No such child has ended.
    Nothing,
}

/// Reap the child `id`, or else the first one that has ended, if it has ended and
/// is an orphan.
///
/// A child that someone here waits for is always known: a launch counts as in
/// progress until its child is registered, or until it has failed and the child is
/// reaped, and the registration lasts until the owner has the status. A launch begins and
/// registers under the lock that is held here, so neither can change between the
/// check and the reap. A child that has ended keeps its PID until then.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn reap_if_orphan(id: Option<u32>) -> EndedChild {
    let _state = PROCESS_OWNERSHIP_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if STATUS_CHILD_LAUNCHES.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        return EndedChild::Launching;
    }
    let (kind, number) = id.map_or((libc::P_ALL, 0), |id| (libc::P_PID, id));
    // SAFETY: P_ALL ignores the number, siginfo is initialized, and WNOWAIT leaves
    // the child as it is. A process that is no child of this one is an error.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    if unsafe { libc::waitid(kind, number, &mut info, options) } != 0 {
        return EndedChild::Nothing;
    }
    // SAFETY: a successful waitid initialized the siginfo union, and the PID is
    // zero if no child has ended.
    let pid = unsafe { info.si_pid() };
    let Ok(id @ 1..) = u32::try_from(pid) else {
        return EndedChild::Nothing;
    };
    if is_registered_session_leader(id) || is_registered_status_child(id) {
        return EndedChild::Owned;
    }
    let process = linux_process_info(id);
    let mut status = 0;
    // SAFETY: the child has ended, so this returns at once.
    if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } != pid {
        return EndedChild::Nothing;
    }
    if let Some(process) = process {
        forget_session_descendant(&process.identity);
    }
    EndedChild::Orphan
}

/// Reap already-exited direct adoptees after a proven normal completion.
///
/// Reaping the retained leader first lets `waitid(P_ALL)` distinguish
/// `ECHILD` (nothing else to reap) without walking the host process table.
/// Every candidate is revalidated against live registrations before its
/// status is consumed: recorded adoptees, members of live sessions, and (in
/// an exclusively owned process) unregistered direct zombies. Foreign
/// children and retained handles keep their status; overlapping launches
/// only delay discovery.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn reap_ready_adopted_zombies(deadline: Instant) -> std::io::Result<()> {
    // This lock covers only nonblocking post-exit observation/reaping. It does
    // not serialize launches or waits, but prevents parallel completion paths
    // from both claiming the same WNOWAIT zombie.
    let _reaper = ADOPTED_ZOMBIE_REAPER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    // A deadline may expire immediately after KILL verification while a
    // finite set of already-waitable adoptees remains. Draining those with
    // WNOHANG cannot block, so permit a bounded number of terminal
    // observations after the wall-clock boundary. The cap prevents a child
    // churner from turning this best-effort drain into an unbounded loop.
    let mut expired_attempts = 0usize;
    let mut skipped = std::collections::BTreeSet::new();
    loop {
        // No launch-quiescence wait: every candidate below is revalidated
        // against live registrations before its status is consumed, and a
        // zombie retains its PID until then, so overlapping launches can only
        // delay discovery. Waiting for global quiescence starves under
        // sustained parallel spawning instead.
        if Instant::now() >= deadline {
            if expired_attempts >= 1024 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "adopted subprocess reaping exceeded its deadline",
                ));
            }
            expired_attempts += 1;
        }
        let fork_registration = STATUS_CHILD_FORK_REGISTRATION
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // SAFETY: P_ALL ignores the id argument, siginfo is initialized, and
        // WNOWAIT retains the exact child until its boundary is checked.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let waited = unsafe {
            libc::waitid(
                libc::P_ALL,
                0,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if waited != 0 {
            drop(fork_registration);
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ECHILD) => Ok(()),
                Some(libc::EINTR) => continue,
                _ => Err(error),
            };
        }
        // SAFETY: successful waitid initialized the siginfo union for a child
        // state result; si_pid is the documented discriminator for WEXITED.
        let pid = unsafe { info.si_pid() };
        if pid == 0 {
            drop(fork_registration);
            return Ok(());
        }
        let pid = u32::try_from(pid).map_err(|_| {
            std::io::Error::other("waitid returned an invalid adopted subprocess PID")
        })?;
        if is_registered_session_leader(pid) || is_registered_status_child(pid) {
            // waitid(P_ALL) cannot advance past a protected waitable child
            // without reaping it. Drain recorded adoptees behind it by PID,
            // then sweep each live leader's group for unrecorded stragglers;
            // both preserve that owner's retained status handle without a
            // host-wide snapshot.
            drop(fork_registration);
            reap_recorded_descendants()?;
            return reap_session_group_stragglers(deadline);
        }
        let outcome = reap_observed_candidate(pid, &mut skipped);
        drop(fork_registration);
        match outcome {
            Ok(ReapCandidateOutcome::PassComplete) => return Ok(()),
            Ok(ReapCandidateOutcome::YieldAndReobserve) => {
                std::thread::yield_now();
                continue;
            }
            Ok(ReapCandidateOutcome::Reobserve) => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Reap unrecorded same-group stragglers of live sessions after the `P_ALL`
/// drain met a protected child. An isolated session leader owns its process
/// group, so `waitid(P_PGID)` reaches members the global drain cannot name
/// without enumerating the host table; members that left their leader's
/// group wait for a pass whose `P_ALL` drain is unblocked. A protected
/// child inside a swept group pins that group the way it pins `P_ALL`: its
/// owner releases it, and a later pass continues.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn reap_session_group_stragglers(deadline: Instant) -> std::io::Result<()> {
    let leaders = active_session_boundaries()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .keys()
        .copied()
        .collect::<Vec<_>>();
    for leader in leaders {
        reap_group_stragglers(leader, deadline)?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn reap_group_stragglers(pgid: u32, deadline: Instant) -> std::io::Result<()> {
    let mut expired_attempts = 0usize;
    let mut skipped = std::collections::BTreeSet::new();
    loop {
        if Instant::now() >= deadline {
            if expired_attempts >= 1024 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "adopted subprocess reaping exceeded its deadline",
                ));
            }
            expired_attempts += 1;
        }
        let fork_registration = STATUS_CHILD_FORK_REGISTRATION
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // SAFETY: siginfo is initialized and P_PGID names one process group.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let waited = unsafe {
            libc::waitid(
                libc::P_PGID,
                pgid,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if waited != 0 {
            drop(fork_registration);
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ECHILD) => Ok(()),
                Some(libc::EINTR) => continue,
                _ => Err(error),
            };
        }
        // SAFETY: successful waitid initialized the siginfo union for a child
        // state result; si_pid is the documented discriminator for WEXITED.
        let pid = unsafe { info.si_pid() };
        if pid == 0 {
            drop(fork_registration);
            return Ok(());
        }
        let pid = u32::try_from(pid).map_err(|_| {
            std::io::Error::other("waitid returned an invalid adopted subprocess PID")
        })?;
        if is_registered_session_leader(pid) || is_registered_status_child(pid) {
            drop(fork_registration);
            return Ok(());
        }
        let outcome = reap_observed_candidate(pid, &mut skipped);
        drop(fork_registration);
        match outcome {
            Ok(ReapCandidateOutcome::PassComplete) => return Ok(()),
            Ok(ReapCandidateOutcome::YieldAndReobserve) => {
                std::thread::yield_now();
                continue;
            }
            Ok(ReapCandidateOutcome::Reobserve) => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Snapshot-based adopted-zombie drain, retained for direct test coverage
/// of the portable-fallback and overlapping-launch topologies. Production
/// teardown reaches adoptees behind a protected child through
/// [`reap_recorded_descendants`] plus [`reap_session_group_stragglers`]
/// instead, so no production pass pays a host-wide snapshot.
#[cfg(all(test, target_os = "linux"))]
fn scan_and_reap_unregistered_zombies(deadline: Instant) -> std::io::Result<()> {
    // Single pass with no launch quiescence: each candidate is revalidated
    // against live registrations inside reap_observed_zombie, and a zombie
    // retains its PID until consumed, so overlapping activity can only delay
    // discovery of a later zombie to the next pass.
    let processes = process_snapshot(deadline)
        .ok_or_else(|| std::io::Error::other("could not inspect adopted subprocesses"))?;
    let _fork_registration = STATUS_CHILD_FORK_REGISTRATION
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for process in processes.into_iter().filter(|process| {
        process.parent == std::process::id()
            && !process.live
            && !is_registered_session_leader(process.pid)
            && !is_registered_status_child(process.pid)
            && reaper_may_consume(process)
    }) {
        reap_observed_zombie(&process)?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn reap_observed_zombie(process: &ProcessInfo) -> std::io::Result<()> {
    // A zombie retains its numeric PID until wait consumes it. WNOWAIT plus a
    // second start-generation read makes the no-pidfd fallback identity-safe.
    // SAFETY: siginfo is initialized and P_PID names the observed positive PID.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let waited = unsafe {
        libc::waitid(
            libc::P_PID,
            process.pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if waited != 0 {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ECHILD) {
            Ok(())
        } else {
            Err(error)
        };
    }
    // SAFETY: successful waitid initialized the WEXITED siginfo fields.
    if unsafe { info.si_pid() } != process.pid as i32 {
        return Ok(());
    }
    let Some(current) = linux_process_info(process.pid) else {
        return Ok(());
    };
    if current.identity != process.identity
        || current.live
        || current.parent != std::process::id()
        || is_registered_session_leader(process.pid)
        || is_registered_status_child(process.pid)
        || !reaper_may_consume(process)
    {
        return Ok(());
    }
    let mut status = 0;
    // SAFETY: WNOWAIT retained this exact revalidated zombie child.
    let reaped = unsafe { libc::waitpid(process.pid as i32, &mut status, libc::WNOHANG) };
    if reaped == process.pid as i32 {
        forget_session_descendant(&process.identity);
        Ok(())
    } else if reaped < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
        // Another recorded owner consumed the status first; the record stays
        // until its start generation proves reuse, which a stale entry can
        // never match.
        Ok(())
    } else if reaped < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Err(std::io::Error::other("adopted subprocess was not reaped"))
    }
}

impl Drop for OwnedSession {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = stop_session(child, libc::SIGKILL);
        }
    }
}

/// Stop a worker wave under one shared grace deadline. Each retained child
/// reserves its own SID until every final signal has been delivered.
pub(crate) fn stop_sessions(
    children: &mut [Child],
    first_signal: i32,
) -> Vec<std::io::Result<std::process::ExitStatus>> {
    let mut tick = || Ok(());
    stop_sessions_with_tick(children, first_signal, &mut tick).0
}

/// Stop a parallel wave of fully owned sessions under one shared deadline.
/// Their leases and boundary registrations remain live until the shared
/// process-table pass has completed, so one worker cannot lose attribution
/// while an adjacent worker is still being torn down.
pub(crate) fn stop_owned_sessions(
    sessions: &mut [OwnedSession],
    first_signal: i32,
) -> Vec<std::io::Result<std::process::ExitStatus>> {
    if sessions.iter().any(|session| session.child.is_none()) {
        CLEANUP_INCOMPLETE.store(true, std::sync::atomic::Ordering::SeqCst);
        return (0..sessions.len())
            .map(|_| Err(std::io::Error::other("owned session lost its child handle")))
            .collect();
    }
    let mut children = Vec::with_capacity(sessions.len());
    for session in sessions.iter_mut() {
        children.push(session.child.take().expect("prevalidated owned child"));
    }
    let mut results = stop_sessions(&mut children, first_signal);
    let lease_deadline = cleanup_deadline();
    for (session, result) in sessions.iter_mut().zip(&mut results) {
        if result.is_err() {
            continue;
        }
        if let Err(error) = session.lease.await_closed(lease_deadline) {
            *result = Err(lease_failure(&error));
        }
    }
    if results.iter().any(std::result::Result::is_err) {
        CLEANUP_INCOMPLETE.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    results
}

fn stop_sessions_with_tick(
    children: &mut [Child],
    first_signal: i32,
    tick: &mut dyn FnMut() -> std::io::Result<()>,
) -> (
    Vec<std::io::Result<std::process::ExitStatus>>,
    std::io::Result<()>,
) {
    let mut sessions: Vec<_> = children
        .iter()
        .map(|child| Session::new(child.id()))
        .collect();
    let mut graceful_deadline = cleanup_deadline();
    // TERM receives the historical one-second grace. KILL verification and
    // final reaping share one additional bounded window rather than renewing
    // a full deadline at each stage; retain half a grace of scan margin for a
    // busy host without allowing teardown latency to accumulate unboundedly.
    // `kill_verification_deadline` may finish an in-progress proof past this
    // window (at most `KILL_VERIFY_LATE_ATTEMPTS` walks) instead of reporting
    // a dead session as incomplete.
    let mut hard_deadline = graceful_deadline
        + Duration::from_millis(GRACE_ATTEMPTS as u64 * GRACE_INTERVAL_MS * 3 / 2);
    // The grace is time the TERM handler gets while this supervisor services
    // it (draining its output through `tick`), not time spent walking the
    // process table. Slow walks are refunded to the deadline, capped at one
    // extra grace, and the next walk waits as long as the slow one took, so
    // within that cap drain-only rounds get (W - 50ms) / (2W - 50ms) of the
    // time around a walk of W, just under half for slow walks. Walks of a
    // second or more exhaust the cap quickly and can still starve a handler.
    // An uncatchable first signal (the drop path's KILL) has no handler to
    // service, so its grace is never extended.
    let grace_cap = if first_signal == libc::SIGKILL || first_signal == libc::SIGSTOP {
        graceful_deadline
    } else {
        graceful_deadline + grace_duration()
    };
    let original_graceful_deadline = graceful_deadline;
    // Deliver to the retained leader before a potentially expensive global
    // snapshot. On pidfd-capable systems every other member is then delivered
    // exactly once after discovery; portable/old-kernel systems use one
    // anchored group delivery and reserve later catchable delivery for newly
    // pinned identities.
    let initial_deliveries = sessions
        .iter_mut()
        .map(|session| session.signal_before_observation(first_signal))
        .collect::<Vec<_>>();
    let walk_started = Instant::now();
    #[cfg(test)]
    if let Some(delay) = GRACE_DISCOVERY_DELAY.with(std::cell::Cell::take) {
        std::thread::sleep(delay);
    }
    let discovery = observe_sessions(&mut sessions, graceful_deadline);
    #[cfg(test)]
    {
        GRACE_DISCOVERY_WALK.with(|walk| walk.set(Some(walk_started.elapsed())));
        GRACE_DISCOVERY_ENDED.with(|ended| ended.set(Some(Instant::now())));
    }
    let (refunded_deadline, drain_gap) =
        grace_after_walk(graceful_deadline, grace_cap, walk_started.elapsed());
    graceful_deadline = refunded_deadline;
    // The discovery walk's drain gap only serves members it found alive and
    // signaled. If it saw the session empty, the remaining work is proof; if
    // it was refused or failed, members may still be unsignaled. Either way
    // walk at once instead of draining a handler that may not exist.
    let mut next_walk = if discovery == Some(false) {
        drain_gap
    } else {
        Instant::now()
    };
    #[cfg(test)]
    GRACE_DEADLINE_AFTER_DISCOVERY.with(|slot| slot.set(Some(graceful_deadline)));
    for (session, delivery) in sessions.iter_mut().zip(initial_deliveries) {
        session.finish_initial_delivery(first_signal, delivery);
    }
    let mut tick_result = tick();
    let mut consecutive_empty = 0;
    // Guarantee one observe-and-signal round even if the pre-loop
    // snapshot starved past the grace deadline. Giving up with zero
    // graceful rounds would KILL a session that was never signaled
    // (a late child observed only in the hard phase dies uncatchably
    // instead of trapping). A forced round runs after the grace deadline,
    // so it walks with a deadline that is still live: a snapshot refuses
    // to start once its deadline has passed, and a refused walk would
    // observe and signal nothing. The hard phase still requires its own
    // two empties below, so a late round only ever adds delivery, never
    // weakens verification.
    let mut walked = false;
    while !walked || Instant::now() < graceful_deadline {
        // After a slow walk, including the discovery walk, rounds only
        // drain until the walk's cost has been matched; skipping a walk
        // delays discovery of a new member but never weakens the empty
        // proof, which still needs walks. The guaranteed round is forced
        // only once the grace has run out without one.
        let now = Instant::now();
        let walk = now >= next_walk || (!walked && now >= graceful_deadline);
        if walk {
            walked = true;
            let walk_started = Instant::now();
            // Only the forced round starts after the grace deadline; give it
            // a live deadline. Ordinary rounds keep the grace deadline.
            let walk_deadline = if walk_started >= graceful_deadline {
                walk_started + Duration::from_millis(GRACE_INTERVAL_MS)
            } else {
                graceful_deadline
            };
            let observed = graceful_observe(&mut sessions, walk_deadline);
            #[cfg(test)]
            {
                GRACE_WALK_RESULTS.with(|results| results.borrow_mut().push(observed));
                GRACE_WALK_COSTS.with(|costs| costs.borrow_mut().push(walk_started.elapsed()));
            }
            (graceful_deadline, next_walk) =
                grace_after_walk(graceful_deadline, grace_cap, walk_started.elapsed());
            if sessions_stably_empty(observed, &mut consecutive_empty) {
                // Confirm before breaking: two snapshots can both miss a
                // process that is mid-exec (unreadable environ) or
                // mid-reparent, and breaking skips settle, KILL, and
                // verification entirely, leaking it. One more complete
                // snapshot either confirms the emptiness or reopens the
                // round so the newly visible member is delivered below.
                let walk_started = Instant::now();
                let confirm = graceful_observe(&mut sessions, graceful_deadline);
                (graceful_deadline, next_walk) =
                    grace_after_walk(graceful_deadline, grace_cap, walk_started.elapsed());
                if sessions_stably_empty(confirm, &mut consecutive_empty) {
                    break;
                }
            }
            next_walk = drain_gap_end(next_walk, consecutive_empty);
            for session in &mut sessions {
                // New members receive one exact signal through retained
                // authority. A group-wide retry is reserved for a newly
                // observed same-group cohort that the platform could not
                // pin safely.
                session.signal_new(first_signal);
            }
        }
        // Drain several bounded chunks per process-table pass. Snapshotting a
        // busy host can dominate the loop; one small drain per scan can make
        // a cooperative TERM handler hit the grace deadline merely because
        // it is flushing its final diagnostics.
        #[cfg(test)]
        let drain_started = Instant::now();
        for _ in 0..4 {
            let next_tick = tick();
            if tick_result.is_ok() {
                tick_result = next_tick;
            }
        }
        std::thread::sleep(walk_pause(consecutive_empty));
        #[cfg(test)]
        GRACE_DRAIN_TIME.with(|time| time.set(time.get() + drain_started.elapsed()));
    }
    // A refunded grace delays the KILL phase by the same amount; shift its
    // window too so certification keeps its budget (at most one extra grace).
    hard_deadline += graceful_deadline.saturating_duration_since(original_graceful_deadline);
    if consecutive_empty < 2 {
        // Escalation is a verification phase, not a fire-and-forget signal.
        // Keep the leader unreaped so its original process-group ID remains
        // reserved until two complete snapshots prove the session empty.
        consecutive_empty = 0;
        // Settle round: a member forked during the final grace observation
        // was never observed, so it never received the catchable signal and
        // may never have been scheduled. KILLing it immediately would deny
        // the trap the graceful protocol promises: a newborn whose first
        // schedule lands after the KILL dies silently instead of trapping.
        // Observe once more, deliver the catchable signal to anything never
        // signaled, and yield one scheduling quantum before the first group
        // KILL. The trap's execution is not observable from the supervisor,
        // so this is a deliberate bounded settle rather than a condition
        // wait; a member forked during the sleep itself still dies
        // KILL-first, so this narrows the race rather than eliminating it
        // (elimination would need per-member delivery tracking). Skipped
        // when the first signal is uncatchable (KILL, STOP): no handler can
        // run, so there is no trap to protect (the drop-path caller).
        // Pidfd-capable platforms only: the round exists to DELIVER the
        // catchable signal to never-signaled members, which needs exact
        // process authority. Portable cleanup deliberately leaves an
        // unpinned late member for the anchored group KILL phase; running
        // the round there would add no delivery and could only trip the
        // fail-closed authority refusal on a path that previously KILLed.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if first_signal != libc::SIGKILL && first_signal != libc::SIGSTOP {
            let settle_start = Instant::now();
            let observed = observe_sessions(&mut sessions, hard_deadline);
            sessions_stably_empty(observed, &mut consecutive_empty);
            for session in &mut sessions {
                session.signal_new(first_signal);
            }
            for _ in 0..4 {
                let next_tick = tick();
                if tick_result.is_ok() {
                    tick_result = next_tick;
                }
            }
            std::thread::sleep(Duration::from_millis(GRACE_INTERVAL_MS));
            // The settle round is delivery, not verification: refund its
            // cost to the hard deadline so the later KILL keeps its full
            // certification budget instead of starving it on a host whose
            // scans are already slow.
            hard_deadline += settle_start.elapsed();
        }
        for session in &mut sessions {
            // KILL first, then use complete snapshots to discover and
            // deliver to any late members before certifying stable absence.
            // The settle round above already gave never-signaled members
            // their catchable delivery; no further pre-KILL snapshot is
            // needed here.
            session.signal_all(libc::SIGKILL);
        }
        let mut late_attempts = 0u32;
        // The previous walk's result (`None` once a walk was refused) and the
        // end of the dying grace, once it has started.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let (mut last_walk, mut dying_until) = (None, None);
        while let Some(pass_deadline) = {
            match kill_verification_deadline(Instant::now(), hard_deadline, late_attempts) {
                Some(deadline) => {
                    if deadline > hard_deadline {
                        late_attempts += 1;
                    }
                    Some(deadline)
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                None => dying_grace_deadline(&sessions, last_walk, &mut dying_until),
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                None => None,
            }
        } {
            #[cfg(test)]
            let observed = kill_phase_observation_override()
                .unwrap_or_else(|| observe_sessions(&mut sessions, pass_deadline));
            #[cfg(not(test))]
            let observed = observe_sessions(&mut sessions, pass_deadline);
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                last_walk = observed;
            }
            if sessions_stably_empty(observed, &mut consecutive_empty) {
                break;
            }
            for session in &mut sessions {
                session.signal_all(libc::SIGKILL);
            }
            for _ in 0..4 {
                let next_tick = tick();
                if tick_result.is_ok() {
                    tick_result = next_tick;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if consecutive_empty < 2 {
            for session in &mut sessions {
                session.note_survivors();
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    let pending = sessions
        .iter_mut()
        .map(Session::take_members)
        .collect::<Vec<_>>();

    let statuses = children
        .iter_mut()
        .map(|child| wait_child_until(child, hard_deadline))
        .collect::<Vec<_>>();

    #[cfg(any(target_os = "linux", target_os = "android"))]
    let reaped = reap_owned(pending, hard_deadline, wait_member);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    for (session, reaped) in sessions.iter_mut().zip(reaped) {
        if !reaped {
            session.record_error(std::io::Error::other(
                "could not reap every owned subprocess identity",
            ));
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Err(error) = reap_ready_adopted_zombies(hard_deadline) {
        for session in &mut sessions {
            session.record_error(std::io::Error::new(error.kind(), error.to_string()));
        }
    }

    let results = statuses
        .into_iter()
        .zip(&mut sessions)
        .map(|(status, session)| match session.error.take() {
            Some(error) => Err(error),
            None => status,
        })
        .collect();
    (results, merge_authority_errors(&mut sessions, tick_result))
}

/// Surface portable fail-closed refusals as the supervision call's error.
///
/// An authority refusal is not a cleanup verification failure: the reap
/// outcome stays intact and the refusal travels the deferred-error channel
/// so `decide_after_cleanup` returns it instead of suppressing the outcome
/// into `CleanupIncomplete`. First refusal wins; an existing tick error
/// takes precedence.
fn merge_authority_errors(
    sessions: &mut [Session],
    tick_result: std::io::Result<()>,
) -> std::io::Result<()> {
    tick_result?;
    for session in sessions {
        if let Some(error) = session.authority_error.take() {
            return Err(error);
        }
    }
    Ok(())
}

/// Deadline for the next post-KILL verification pass, or `None` when the
/// hard phase is over.
///
/// Before `hard_deadline` every pass shares it. Past it, KILL has already
/// been delivered to every known member, so the remaining work is proof,
/// not delivery or responsiveness: a loaded host whose graceful loop
/// overran its deadline can reach this phase with no budget left, with an
/// empty first snapshot whose confirming pass would start late, or with a
/// first late walk that still sees a just-KILLed member that has not yet
/// become a zombie. Failing then reports `CleanupIncomplete` (exit 125)
/// for a session that is dead or about to be. So, while the proof is
/// incomplete, late walks continue (the loop re-delivers KILL after any
/// walk that is not empty) until `KILL_VERIFY_LATE_ATTEMPTS` have started.
/// Each late attempt gets a fresh snapshot budget because a walk never
/// starts past its deadline (the budget gates the start, not the walk's
/// full duration). Three late walks certify after at most one walk that
/// is refused or still sees a live member, followed by two empty ones.
/// The proof is never weakened: certification still needs two consecutive
/// empty snapshots, and a member still live after the cap is reported as
/// a survivor as before, unless procfs proves it is dying (Linux and
/// Android; see `dying_grace_deadline`).
fn kill_verification_deadline(
    now: Instant,
    hard_deadline: Instant,
    late_attempts: u32,
) -> Option<Instant> {
    if now < hard_deadline {
        Some(hard_deadline)
    } else if late_attempts >= KILL_VERIFY_LATE_ATTEMPTS {
        None
    } else {
        Some(now + COMPLETION_SNAPSHOT_BUDGET)
    }
}

/// How long a KILL phase whose late walks are spent may keep verifying
/// members the kernel is still finishing (see `dying_grace_deadline`).
///
/// A SIGKILLed task acts on the signal only when it leaves the kernel, and
/// some operations do not return early for it: an `fsync` waiting on
/// writeback, or a filesystem lock or transaction that a btrfs host under
/// write load holds for several seconds. Bounded so that a task stuck for
/// good (a hung network mount) still fails cleanup within this much more
/// time.
#[cfg(any(target_os = "linux", target_os = "android"))]
const KILL_DYING_GRACE: Duration = Duration::from_secs(10);

/// Next walk deadline for a KILL phase whose late walks are spent, or
/// `None` to stop and report.
///
/// The late walks prove a session empty when its members die promptly. A
/// member can instead stay non-zombie for seconds after the KILL while the
/// kernel finishes an uninterruptible operation, and reporting it then
/// fails a session that is about to be clean with `CleanupIncomplete`
/// (exit 125; for `dot test`, the whole run).
/// So, once, the phase gets `KILL_DYING_GRACE` more: it waits on direct
/// procfs reads (no host-wide walk) until every member the last walk saw
/// live is dead, then walks again under the usual two-empty-walks proof
/// (every walk that is not empty re-delivers KILL as before).
/// Nothing is certified early: the grace ends, and the survivor is
/// reported as before, as soon as any member lacks proof that it is dying
/// (no queued KILL and not exiting, so possibly never signalable, or
/// unreadable), after a refused walk, or when the grace runs out. A proof
/// one empty walk short gets its confirming walk, even at the end of the
/// grace.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn dying_grace_deadline(
    sessions: &[Session],
    last_walk: Option<bool>,
    until: &mut Option<Instant>,
) -> Option<Instant> {
    let empty = last_walk?;
    let until = *until.get_or_insert_with(|| Instant::now() + kill_dying_grace());
    let now = Instant::now();
    if now >= until {
        // A proof one empty walk short still gets its confirming walk, so a
        // member that died just before the end is not reported. Any other
        // walk past the end is refused, which keeps the grace bounded.
        return empty.then(|| now + COMPLETION_SNAPSHOT_BUDGET);
    }
    if !empty
        && sessions
            .iter()
            .all(|session| session.live_survivors().is_empty())
    {
        // A walk that is not empty with nothing live to wait for (the
        // leader missing from the snapshot, say) cannot be helped by
        // waiting; walking again for the whole grace would only burn it.
        return None;
    }
    poll_until(until, || {
        let mut dying = false;
        for session in sessions {
            for (pid, start) in session.live_survivors() {
                match survivor_fate(pid, start) {
                    Fate::Dead => {}
                    Fate::Dying => dying = true,
                    Fate::Live => return Err(std::io::Error::other("survivor is not dying")),
                }
            }
        }
        Ok((!dying).then_some(()))
    })
    .ok()?;
    Some(Instant::now() + COMPLETION_SNAPSHOT_BUDGET)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn kill_dying_grace() -> Duration {
    #[cfg(test)]
    if let Some(grace) = KILL_DYING_GRACE_OVERRIDE.with(std::cell::Cell::get) {
        return grace;
    }
    KILL_DYING_GRACE
}

// Test seams for the dying grace: queued fates replace `survivor_fate` reads
// one per call (real reads resume once the queue is empty), and the grace
// override shortens the cap. Thread-local like the observation seam below.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
thread_local! {
    static KILL_DYING_FATES: std::cell::RefCell<std::collections::VecDeque<Fate>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    static KILL_DYING_GRACE_OVERRIDE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

// Test seam for the post-KILL verification loop: each queued entry replaces
// one walk's observation (`None` = refused walk, `Some(false)` = a member
// still seen live), so loop accounting can be exercised deterministically.
// Thread-local because the loop runs on the calling test's thread.
#[cfg(test)]
thread_local! {
    static KILL_PHASE_OBSERVATIONS: std::cell::RefCell<std::collections::VecDeque<Option<bool>>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

#[cfg(test)]
fn kill_phase_observation_override() -> Option<Option<bool>> {
    KILL_PHASE_OBSERVATIONS.with(|queue| queue.borrow_mut().pop_front())
}

/// The TERM grace as a duration (`cleanup_deadline` measures from now).
fn grace_duration() -> Duration {
    Duration::from_millis(GRACE_ATTEMPTS as u64 * GRACE_INTERVAL_MS)
}

/// Updates the TERM grace after a graceful-phase walk that took `spent`.
///
/// Returns the new grace deadline and the earliest start of the next walk.
/// A walk within one grace interval is ordinary polling and changes
/// nothing. The excess of a slower walk was time the supervisor could not
/// drain a TERM handler's output, so it is refunded to the deadline, never
/// past `cap` (one extra grace), and the next walk waits that long so the
/// handler gets drain-only rounds in between. Teardown stays bounded: the
/// graceful phase ends by `cap` plus one walk already in progress, or, when
/// the discovery walk itself ran past `cap`, by the end of that walk plus the
/// one forced round. A `cap` at the deadline disables both (nothing to
/// service).
fn grace_after_walk(deadline: Instant, cap: Instant, spent: Duration) -> (Instant, Instant) {
    if cap <= deadline {
        return (deadline, Instant::now());
    }
    let excess = spent.saturating_sub(Duration::from_millis(GRACE_INTERVAL_MS));
    ((deadline + excess).min(cap), Instant::now() + excess)
}

/// When the next graceful walk may start, given `next_walk` from
/// `grace_after_walk` and the current run of empty observations. A drain gap
/// only helps a handler that is still running; once a walk has seen the
/// session empty, the remaining work is proof, so the next walk is not
/// delayed.
fn drain_gap_end(next_walk: Instant, consecutive_empty: u8) -> Instant {
    if consecutive_empty > 0 {
        next_walk.min(Instant::now())
    } else {
        next_walk
    }
}

/// How long a graceful round waits before the next walk may start.
///
/// The wait gives a TERM handler time to run and its output time to arrive. A
/// session that the last walk saw empty has neither, and what remains is proof.
/// Without a session snapshot to certify a normal completion, macOS proves
/// every finished `Strict` command through this loop, so a full wait there was
/// most of the time a short command took.
///
/// Only the gap between the first two empty walks gets shorter: the third has
/// always followed the second at once. A process that all three miss usually
/// still holds the session's lease, and cleanup waits for that to close.
///
/// Linux keeps the full wait. A process there can be unreadable for a moment
/// while it execs, so walks that follow each other closely can all miss it.
fn walk_pause(consecutive_empty: u8) -> Duration {
    if cfg!(target_os = "macos") && consecutive_empty > 0 {
        Duration::from_millis(1)
    } else {
        Duration::from_millis(20)
    }
}

/// One graceful-phase process-table walk.
fn graceful_observe(sessions: &mut [Session], deadline: Instant) -> Option<bool> {
    #[cfg(test)]
    GRACE_WALK_STARTS.with(|starts| starts.borrow_mut().push(Instant::now()));
    #[cfg(test)]
    if let Some(cost) = GRACE_CANNED_WALKS.with(|walks| walks.borrow_mut().pop_front()) {
        std::thread::sleep(cost);
        return Some(false);
    }
    observe_sessions(sessions, deadline)
}

// Test seam: each queued entry replaces one graceful-loop walk on this
// thread (the initial discovery walk stays real) with a walk that takes that
// long and still sees a live member, standing in for a loaded host whose
// walks take most of the grace.
#[cfg(test)]
thread_local! {
    static GRACE_CANNED_WALKS: std::cell::RefCell<std::collections::VecDeque<Duration>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    // How long this thread's last initial (real) discovery walk took.
    static GRACE_DISCOVERY_WALK: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
    // Extra time added to the next discovery walk, standing in for a loaded
    // host whose first walk is slow; the walk itself stays real.
    static GRACE_DISCOVERY_DELAY: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
    // The grace deadline after this thread's last discovery walk's refund.
    static GRACE_DEADLINE_AFTER_DISCOVERY: std::cell::Cell<Option<Instant>> =
        const { std::cell::Cell::new(None) };
    // When this thread's last discovery walk ended.
    static GRACE_DISCOVERY_ENDED: std::cell::Cell<Option<Instant>> =
        const { std::cell::Cell::new(None) };
    // When each graceful-loop walk on this thread started.
    static GRACE_WALK_STARTS: std::cell::RefCell<Vec<Instant>> =
        const { std::cell::RefCell::new(Vec::new()) };
    // What each graceful-loop walk on this thread observed.
    static GRACE_WALK_RESULTS: std::cell::RefCell<Vec<Option<bool>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    // How long each graceful-loop walk on this thread took.
    static GRACE_WALK_COSTS: std::cell::RefCell<Vec<Duration>> =
        const { std::cell::RefCell::new(Vec::new()) };
    // Time this thread's graceful loops spent in drain rounds.
    static GRACE_DRAIN_TIME: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(Duration::ZERO) };
}

/// Clears every graceful-loop test seam on this thread when dropped, so a
/// failing test cannot leak queued walks or growing records into the next.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
struct ResetGraceSeams;

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
impl ResetGraceSeams {
    fn begin() -> Self {
        Self::clear();
        Self
    }

    fn clear() {
        GRACE_CANNED_WALKS.with(|walks| walks.borrow_mut().clear());
        GRACE_DISCOVERY_WALK.with(|walk| walk.set(None));
        GRACE_DISCOVERY_DELAY.with(|delay| delay.set(None));
        GRACE_DEADLINE_AFTER_DISCOVERY.with(|slot| slot.set(None));
        GRACE_DISCOVERY_ENDED.with(|ended| ended.set(None));
        GRACE_WALK_STARTS.with(|starts| starts.borrow_mut().clear());
        GRACE_WALK_RESULTS.with(|results| results.borrow_mut().clear());
        GRACE_WALK_COSTS.with(|costs| costs.borrow_mut().clear());
        GRACE_DRAIN_TIME.with(|time| time.set(Duration::ZERO));
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
impl Drop for ResetGraceSeams {
    fn drop(&mut self) {
        Self::clear();
    }
}

/// Upper bound on post-KILL verification walks started after the shared
/// hard deadline. See `kill_verification_deadline`.
const KILL_VERIFY_LATE_ATTEMPTS: u32 = 3;

/// Require two complete snapshots without a live session member. Process-table
/// enumeration is not atomic: a member can fork a replacement and exit between
/// entries, making one pass appear empty even though the owned session remains
/// active. An unavailable snapshot is likewise not evidence of quiescence.
fn sessions_stably_empty(observed: Option<bool>, consecutive_empty: &mut u8) -> bool {
    if observed == Some(true) {
        *consecutive_empty = consecutive_empty.saturating_add(1);
    } else {
        *consecutive_empty = 0;
    }
    *consecutive_empty >= 2
}

fn observe_sessions(sessions: &mut [Session], deadline: Instant) -> Option<bool> {
    for session in &mut *sessions {
        session.drain_nested_supervisors(deadline);
    }
    let mut processes = process_snapshot(deadline)?;
    // A nested owner publishes before authorizing its first child. If that
    // registration raced the first snapshot, incorporate it and take one
    // post-publication snapshot before any direct delivery decision.
    let mut registration_arrived = false;
    for session in &mut *sessions {
        let before = session.nested_supervisors.len();
        session.drain_nested_supervisors(deadline);
        registration_arrived |= session.nested_supervisors.len() != before;
    }
    if registration_arrived {
        processes = process_snapshot(deadline)?;
        for session in &mut *sessions {
            session.drain_nested_supervisors(deadline);
        }
    }
    // Snapshot helpers have now unregistered, so their short-lived
    // registrations cannot confuse direct-adoptee attribution below.
    let mut finished = true;
    for session in sessions {
        finished &= session.observe_snapshot(&processes);
    }
    Some(finished)
}

/// A retained leader reserves the original session and process-group IDs.
/// Linux and Android members additionally retain pidfds so direct delivery and
/// reaping never act on a reused numeric PID.
struct Session {
    leader: u32,
    current: std::collections::BTreeMap<u32, ProcessInfo>,
    group_delivered: std::collections::BTreeSet<ProcessIdentity>,
    delegated: std::collections::BTreeSet<ProcessIdentity>,
    nested_supervisors: std::collections::BTreeMap<u32, String>,
    control: Option<std::sync::Arc<std::sync::Mutex<NestedControlState>>>,
    control_complete: bool,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    members: std::collections::BTreeMap<u32, OwnedMember>,
    error: Option<std::io::Error>,
    /// Members outside the leader's group that the last walk saw alive. The
    /// next walk owns them by PID alone: without a pidfd, the process that tied
    /// one to this session (a parent, say) can be gone by then, and the member
    /// would pass for a stranger. They are never signaled, so a reused PID could
    /// at worst fail the call.
    escaped: std::collections::BTreeSet<u32>,
    // Portable fail-closed: an unpinned live member refuses unsafe delivery.
    // Holds what the last walk saw; see `unpinned_refusal`.
    // Unlike `error` (which suppresses the outcome into CleanupIncomplete),
    // this surfaces as the supervision call's error so callers must handle
    // the refusal explicitly.
    authority_error: Option<std::io::Error>,
    /// When an undecided mid-exec candidate first held a walk open; see
    /// `PENDING_ADOPTION_GRACE`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pending_since: Option<Instant>,
}

#[derive(Clone, Copy)]
enum InitialDelivery {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    ExactLeader,
    Group(bool),
}

fn requires_direct_signal_authority(process: &ProcessInfo, leader: u32) -> bool {
    process.pid != leader && process.live && process.group != leader
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn member_claim_failure_is_fatal(process: &ProcessInfo, leader: u32) -> bool {
    // The retained leader keeps its original group ID stable, so group
    // delivery remains safe even on old kernels without pidfds. Only a live
    // member that escaped that anchored group requires process-directed
    // authority and therefore fails closed when it cannot be pinned.
    requires_direct_signal_authority(process, leader)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
enum WaitState {
    Reaped,
    Running,
    Interrupted,
    NotChild,
    Terminal,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn wait_member(member: &OwnedMember) -> WaitState {
    use std::os::fd::AsRawFd as _;

    // SAFETY: P_PIDFD binds the wait to the retained descriptor identity;
    // WNOHANG prevents an unadopted grandchild from blocking this pass.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let waited = libc::waitid(
            libc::P_PIDFD,
            member.pidfd.as_raw_fd() as u32,
            &mut info,
            libc::WEXITED | libc::WNOHANG,
        );
        if waited == 0 && info.si_pid() != 0 {
            WaitState::Reaped
        } else if waited == 0 {
            WaitState::Running
        } else {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => WaitState::Interrupted,
                Some(libc::ECHILD) => {
                    let path = format!("/proc/{}/stat", member.process.pid);
                    match read_proc_stat(Path::new(&path)) {
                        Err(error) if proc_process_vanished(&error) => {
                            // The pidfd still names the old process, but no procfs
                            // identity exists to reap: its original parent already
                            // completed the wait before adoption was necessary.
                            // ESRCH is the same churn observed between open and read.
                            WaitState::Reaped
                        }
                        // A row reaped mid-read is the same churn as ESRCH.
                        Ok(stat) if proc_stat_exited(&stat) => WaitState::Reaped,
                        Ok(stat) => match parse_proc_process(member.process.pid, &stat) {
                            Some(current) if current.identity == member.process.identity => {
                                WaitState::NotChild
                            }
                            Some(_) => WaitState::Reaped,
                            None => WaitState::Terminal,
                        },
                        Err(_) => WaitState::Terminal,
                    }
                }
                _ => WaitState::Terminal,
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn reap_owned<T>(
    sessions: Vec<Vec<T>>,
    deadline: Instant,
    mut wait: impl FnMut(&T) -> WaitState,
) -> Vec<bool> {
    let count = sessions.len();
    let mut failed = vec![false; count];
    let mut sessions = sessions.into_iter().enumerate().collect::<Vec<_>>();
    while !sessions.is_empty() {
        for (index, pending) in &mut sessions {
            let mut next = Vec::new();
            let mut not_children = Vec::new();
            let mut progress = false;
            let mut child_pending = false;
            let mut interrupted = false;
            for member in pending.drain(..) {
                match wait(&member) {
                    WaitState::Reaped => progress = true,
                    WaitState::Running => {
                        child_pending = true;
                        next.push(member);
                    }
                    WaitState::Interrupted => {
                        interrupted = true;
                        next.push(member);
                    }
                    // A grandchild can become ours only after its intermediate
                    // parent is reaped later in this pass.
                    WaitState::NotChild => not_children.push(member),
                    WaitState::Terminal => failed[*index] = true,
                }
            }
            if progress || child_pending || interrupted {
                next.extend(not_children);
            } else if !not_children.is_empty() {
                // No retained process in this owned session made adoption
                // progress and none remains a child we can wait for. Dropping
                // these stable handles would falsely report complete cleanup.
                failed[*index] = true;
            }
            *pending = next;
        }
        sessions.retain(|(_, pending)| !pending.is_empty());
        if !sessions.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10).min(deadline.duration_since(now)));
        }
    }
    for (index, pending) in sessions {
        if !pending.is_empty() {
            failed[index] = true;
        }
    }
    failed.into_iter().map(|failed| !failed).collect()
}

impl Session {
    fn new(leader: u32) -> Self {
        Self {
            leader,
            current: std::collections::BTreeMap::new(),
            group_delivered: std::collections::BTreeSet::new(),
            delegated: std::collections::BTreeSet::new(),
            nested_supervisors: std::collections::BTreeMap::new(),
            control: session_control(leader),
            control_complete: true,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            members: std::collections::BTreeMap::new(),
            error: None,
            escaped: std::collections::BTreeSet::new(),
            authority_error: None,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            pending_since: None,
        }
    }

    fn drain_nested_supervisors(&mut self, deadline: Instant) -> bool {
        let Some(control) = self.control.as_ref().cloned() else {
            return self.control_complete;
        };
        if Instant::now() >= deadline {
            // Late, not corrupt: a slow snapshot can straddle the phase
            // deadline, but the phase loop exits on that deadline and the
            // hard phase re-drains with a fresh deadline. Invalidating
            // here would permanently poison the session for one slow
            // observation even when later verification fully succeeds.
            return false;
        }
        let control = control.lock().unwrap_or_else(|error| error.into_inner());
        if !control.complete {
            drop(control);
            self.invalidate_nested_control();
            return false;
        }
        self.nested_supervisors = control
            .supervisors
            .iter()
            .map(|(boundary, pid)| (*pid, boundary.clone()))
            .collect();
        true
    }

    fn invalidate_nested_control(&mut self) {
        self.control_complete = false;
        // Registration frames are only delegation hints. Once the channel is
        // not complete, none of them can suppress direct cleanup; otherwise a
        // valid-looking frame followed by malformed input could manufacture a
        // surviving delegated branch. The eventual error preserves truthful
        // cleanup-incomplete status on platforms without direct authority.
        self.nested_supervisors.clear();
        self.delegated.clear();
    }

    #[cfg(test)]
    fn observe(&mut self, processes: &[ProcessInfo]) -> bool {
        self.observe_snapshot(processes)
    }

    fn observe_snapshot(&mut self, processes: &[ProcessInfo]) -> bool {
        if !self.control_complete {
            self.record_error(std::io::Error::other(
                "nested-supervisor control protocol became invalid",
            ));
        }
        self.current.clear();
        self.delegated.clear();
        let leader = self.leader;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let mut owned = self
            .members
            .values()
            .map(|member| member.process.identity.clone())
            .collect::<std::collections::BTreeSet<_>>();
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let mut owned = std::collections::BTreeSet::new();
        owned.insert(ProcessIdentity {
            pid: leader,
            start: processes
                .iter()
                .find(|process| process.pid == leader)
                .and_then(|process| process.identity.start),
        });
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        owned.extend(self.escaped_identities(processes));
        // Underscored (not cfg-gated): the lookup keeps the session
        // registry helpers live on every platform; only the Linux/Android
        // reconciliation pass below consumes the result.
        let _boundary = session_boundary(leader);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let session_lease = session_lease_inode(leader);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let parent = std::process::id();
        // Test-only diagnosis for the closed-lease fixture (see
        // `ADOPTION_TRACE_TARGET`): what this walk decided about one PID.
        #[cfg(all(test, target_os = "linux"))]
        let mut trace = adoption_trace_target().map(|target| {
            let leader_state = match processes.iter().find(|process| process.pid == leader) {
                None => "absent",
                Some(process) if process.live => "live",
                Some(_) => "zombie",
            };
            // The parent row matters when the ppid is neither the leader nor
            // this supervisor: `inherited` then depends on that row alone.
            let row = processes
                .iter()
                .find(|process| process.pid == target)
                .map(|row| {
                    let parent_row = processes
                        .iter()
                        .find(|process| process.pid == row.parent)
                        .map_or_else(
                            || "absent".to_string(),
                            |parent| format!("present(live={})", parent.live),
                        );
                    format!(
                        "ppid={} parent_row={parent_row} pgid={} sid={} live={}",
                        row.parent, row.group, row.session, row.live
                    )
                });
            (
                target,
                AdoptionWalk {
                    leader: format!("{leader} {leader_state}"),
                    row,
                    ..AdoptionWalk::default()
                },
            )
        });
        // A live direct child still inside exec, whose ownership no check
        // could decide yet (see `BoundaryMatch::Pending`).
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let mut pending_adoption = false;
        let mut changed = true;
        while changed {
            changed = false;
            for process in processes {
                let parent_process = processes
                    .iter()
                    .find(|candidate| candidate.pid == process.parent);
                let inherited =
                    parent_process.is_some_and(|candidate| owned.contains(&candidate.identity));
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let inherited_delegation = parent_process
                    .is_some_and(|candidate| self.delegated.contains(&candidate.identity));
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let direct_adoptee = process.parent == parent;
                // Each fixpoint pass overwrites these (see `AdoptionWalk`).
                // The extra registry reads run only for the traced PID.
                #[cfg(all(test, target_os = "linux"))]
                if let Some((_, walk)) = trace.as_mut().filter(|(target, _)| *target == process.pid)
                {
                    walk.inherited = Some(inherited);
                    walk.direct_adoptee = Some(direct_adoptee);
                    walk.prefiltered = process.session != leader && !inherited && !direct_adoptee;
                    walk.retained_status = Some(is_retained_status_child(process));
                    walk.registered_leader = Some(is_registered_session_leader(process.pid));
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let delegated = !direct_adoptee
                    && (inherited_delegation
                        || parent_process.is_some_and(|parent| {
                            parent.live && self.nested_supervisors.contains_key(&parent.pid)
                        }));
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                let delegated = false;
                if owned.contains(&process.identity) {
                    // Ownership is sticky, but delegation is recomputed every
                    // observation: the set is cleared above, so without this
                    // a delegated child that outlives one grace quantum loses
                    // its delegation and the next delivery round re-signals a
                    // child its nested supervisor already owns (a slow TERM
                    // trap can then run twice). The recompute is pure snapshot
                    // and map lookups, preserving the syscall avoidance below.
                    // The leader itself always evaluates to undelegated here
                    // (its parent is outside the session and can never be a
                    // registered nested supervisor), so delivery to the leader
                    // is unchanged.
                    if delegated && self.delegated.insert(process.identity.clone()) {
                        changed = true;
                    }
                    continue;
                }
                // Skip every syscall below (status registry, environ read,
                // fd-table walk) for processes no ownership rule can match.
                // Adoption requires a direct child of this process; the other
                // rules use only snapshot fields. These pre-filtered processes
                // can never be owned, so they gain no delegation state either
                // (unlike already-owned members, whose delegation is refreshed
                // above).
                #[cfg(any(target_os = "linux", target_os = "android"))]
                if process.session != leader && !inherited && !direct_adoptee {
                    continue;
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                if is_retained_status_child(process) {
                    // Another caller retains this exact wait status. It must
                    // never become a member merely because a dead process no
                    // longer exposes its environment marker. The identity
                    // check keeps a recycled PID from inheriting the skip.
                    continue;
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let adopted = if direct_adoptee
                    && !is_registered_session_leader(process.pid)
                    && !is_retained_status_child(process)
                {
                    // The pre-filter above already excluded every process
                    // this rule cannot adopt; probing this candidate's
                    // environment marker lazily keeps a full-table environ
                    // scan per fixpoint pass from burning the verification
                    // budget on a busy host.
                    let boundary_match = _boundary
                        .as_deref()
                        .map(|boundary| process_boundary(process.pid, boundary));
                    #[cfg(all(test, target_os = "linux"))]
                    if let Some((_, walk)) =
                        trace.as_mut().filter(|(target, _)| *target == process.pid)
                    {
                        walk.boundary_lookup = Some(_boundary.is_some());
                        walk.boundary = boundary_match.as_ref().map(|found| format!("{found:?}"));
                        walk.lease_lookup = Some(session_lease.is_some());
                        if let (Some(expected), Some(found)) =
                            (_boundary.as_deref(), boundary_match.as_ref())
                        {
                            if !matches!(found, BoundaryMatch::Matches | BoundaryMatch::Delegated) {
                                walk.environ = Some(environ_diagnosis(process.pid, expected));
                            }
                        }
                    }
                    match boundary_match.as_ref() {
                        None => false,
                        Some(observed) => match observed {
                            BoundaryMatch::Matches | BoundaryMatch::Delegated => true,
                            // An unregistered direct child without our
                            // boundary marker is either a reparented session
                            // orphan that scrubbed its marker or a foreign
                            // child of an embedded host process. No
                            // registration census can distinguish the two, so
                            // claim only with positive file-descriptor proof
                            // that the candidate inherited this session's
                            // lease. Unproven candidates stay unowned: an
                            // orphan that also closed every descriptor is
                            // indistinguishable from foreign and escapes
                            // rather than risk killing foreign processes.
                            //
                            // A candidate still inside exec (`Pending`) has
                            // no readable marker yet either. The lease can
                            // still prove it ours; otherwise it holds the
                            // walk open below, unowned and unsignaled, until
                            // exec finishes and a later walk can classify it.
                            BoundaryMatch::Absent
                            | BoundaryMatch::Unknown
                            | BoundaryMatch::ForeignMarker
                            | BoundaryMatch::Pending => {
                                let held = session_lease.is_some_and(|lease| {
                                    process_holds_session_lease(process.pid, lease)
                                });
                                #[cfg(all(test, target_os = "linux"))]
                                if let Some((_, walk)) =
                                    trace.as_mut().filter(|(target, _)| *target == process.pid)
                                {
                                    walk.lease_held = Some(held);
                                    if matches!(observed, BoundaryMatch::Pending) {
                                        walk.pending_scope =
                                            Some(pending_candidate_may_be_ours(process, leader));
                                    }
                                }
                                if !held
                                    && process.live
                                    && matches!(observed, BoundaryMatch::Pending)
                                    && pending_candidate_may_be_ours(process, leader)
                                {
                                    pending_adoption = true;
                                }
                                held
                            }
                        },
                    }
                } else {
                    false
                };
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                let adopted = false;
                if process.session == leader || inherited || adopted {
                    owned.insert(process.identity.clone());
                    if delegated {
                        self.delegated.insert(process.identity.clone());
                    }
                    changed = true;
                }
            }
        }
        for process in processes
            .iter()
            .filter(|process| owned.contains(&process.identity))
        {
            self.current.insert(process.pid, process.clone());
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if process.pid != self.leader {
                // Leaders stay out: their retained handles own their status.
                // Members recorded here authorize the adopted-zombie reaper
                // to consume their status once they exit unreaped.
                record_session_descendant(&process.identity);
                let same_identity = self
                    .members
                    .get(&process.pid)
                    .is_some_and(|member| member.process.identity == process.identity);
                #[cfg(all(test, target_os = "linux"))]
                let traced = trace.as_mut().filter(|(target, _)| *target == process.pid);
                if same_identity {
                    #[cfg(all(test, target_os = "linux"))]
                    if let Some((_, walk)) = traced {
                        walk.claim = Some("already a member".to_string());
                    }
                    self.members
                        .get_mut(&process.pid)
                        .expect("observed member")
                        .refresh(process);
                } else {
                    let claimed = OwnedMember::claim(process);
                    #[cfg(all(test, target_os = "linux"))]
                    if let Some((_, walk)) = traced {
                        walk.claim = Some(match &claimed {
                            Ok(Some(_)) => "claimed".to_string(),
                            // Tell a vanished pidfd target, an unreadable
                            // re-read, and a changed identity apart.
                            Ok(None) => format!(
                                "none (observed start {:?}; procfs now {:?})",
                                process.identity.start,
                                linux_process_info_result(process.pid)
                                    .map(|now| now.map(|now| now.identity.start))
                            ),
                            Err(error) => format!("error ({error})"),
                        });
                    }
                    match claimed {
                        Ok(Some(member)) => {
                            self.members.insert(process.pid, member);
                        }
                        Ok(None) => {}
                        Err(error) if member_claim_failure_is_fatal(process, self.leader) => {
                            self.record_error(error);
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        // No per-observation print: the sudo-PTY test's helper writes to
        // a small macOS PTY buffer nobody drains, so hot-path diagnostics
        // flow-control the helper into a 15s timeout (Heisenbug).
        let leader_observed = self.current.contains_key(&self.leader);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        for member in self.members.values_mut() {
            if !self.current.contains_key(&member.process.pid) {
                // A claimed member may change session or disappear. Its pidfd
                // keeps authority stable while procfs supplies only current
                // liveness and topology for the pinned numeric identity.
                member.refresh_from_kernel();
                #[cfg(all(test, target_os = "linux"))]
                if let Some((_, walk)) = trace
                    .as_mut()
                    .filter(|(target, _)| *target == member.process.pid)
                {
                    walk.claim = Some(format!(
                        "member missing from walk, kernel says live={}",
                        member.process.live
                    ));
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        self.judge_unpinned();
        let current_empty = self.current.values().all(|process| !process.live);
        // An undecided mid-exec candidate keeps the walk open: certifying
        // empty now would end teardown before exec finishes and leave a
        // reparented orphan running that the next walk would have owned.
        // The hold is bounded per teardown (see `PENDING_ADOPTION_GRACE`).
        // The grace clock starts only when the candidate is the one thing
        // keeping this walk from certifying, so a hold during the TERM
        // grace (with members still alive) does not spend it.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let otherwise_empty = leader_observed
            && current_empty
            && self.members.values().all(|member| !member.process.live);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let pending_holds = otherwise_empty
            && pending_adoption
            && self
                .pending_since
                .get_or_insert_with(Instant::now)
                .elapsed()
                < PENDING_ADOPTION_GRACE;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let empty = otherwise_empty && !pending_holds;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let empty = leader_observed && current_empty;
        #[cfg(all(test, target_os = "linux"))]
        if let Some((target, mut walk)) = trace {
            walk.owned = processes
                .iter()
                .any(|process| process.pid == target && owned.contains(&process.identity));
            walk.empty = empty;
            record_adoption_walk(&walk);
        }
        empty
    }

    fn record_error(&mut self, error: std::io::Error) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }

    fn signal_group(&mut self, signal: i32) -> bool {
        match signal_group_result(self.leader, signal) {
            Ok(delivered) => delivered,
            Err(error) => {
                self.record_error(error);
                false
            }
        }
    }

    fn signal_before_observation(&mut self, signal: i32) -> InitialDelivery {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        match open_pidfd(self.leader) {
            Ok(PidFd::Open(_)) => {
                // The retained Child prevents leader PID reuse. Delivering to
                // it before the potentially expensive process-table pass
                // keeps cancellation latency bounded; each surviving member
                // discovered afterward receives one exact pidfd delivery.
                signal_pid(self.leader, signal);
                return InitialDelivery::ExactLeader;
            }
            Ok(PidFd::Gone) | Ok(PidFd::Unsupported) => {}
            Err(error) => self.record_error(error),
        }

        InitialDelivery::Group(self.signal_group(signal))
    }

    fn finish_initial_delivery(&mut self, signal: i32, delivery: InitialDelivery) {
        match delivery {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            InitialDelivery::ExactLeader => self.signal_new(signal),
            InitialDelivery::Group(true) => {
                self.note_group_delivery();
                self.signal_new(signal);
            }
            InitialDelivery::Group(false) => {
                signal_pid(self.leader, signal);
                self.signal_new(signal);
            }
        }
    }

    fn note_group_delivery(&mut self) {
        for process in self
            .current
            .values()
            .filter(|process| process.live && process.group == self.leader)
        {
            self.group_delivered.insert(process.identity.clone());
        }
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    fn signal_initial(&mut self, signal: i32) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let complete_exact_cohort = self.current.contains_key(&self.leader)
                && self.current.values().all(|process| {
                    process.pid == self.leader
                        || !process.live
                        || self.delegated.contains(&process.identity)
                        || self
                            .members
                            .get(&process.pid)
                            .is_some_and(|member| member.process.identity == process.identity)
                });
            if complete_exact_cohort {
                // The retained Child pins the leader PID; pidfds pin every
                // pre-snapshot member. Exact delivery leaves a child forked in
                // the observe-to-signal gap untouched until the next snapshot,
                // where it receives one exact TERM instead of group TERM plus
                // a second pidfd TERM.
                signal_pid(self.leader, signal);
                self.signal_new(signal);
                return;
            }
        }

        // Portable/no-pidfd fallback: the retained leader anchors its group,
        // but the kernel exposes no exact identity for every member. One group
        // delivery is safe; a process created in the observation gap may be
        // delivered again when first discovered because exact-once delivery is
        // impossible without stable member authority.
        if self.signal_group(signal) {
            self.note_group_delivery();
        } else {
            signal_pid(self.leader, signal);
        }
        self.signal_new(signal);
    }

    fn signal_new(&mut self, _signal: i32) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let pending = self
                .members
                .iter()
                .filter(|(_, member)| {
                    member.process.live
                        && !member.signaled
                        && !self.delegated.contains(&member.process.identity)
                        && (member.process.group != self.leader
                            || !self.group_delivered.contains(&member.process.identity))
                })
                .map(|(&pid, _)| pid)
                .collect::<Vec<_>>();
            // A traced member left out of this round before its first
            // delivery must say why: a claimed member that is never signaled
            // is one way the closed-lease fixture's survivor could arise.
            #[cfg(all(test, target_os = "linux"))]
            if let Some(member) = adoption_trace_target()
                .filter(|target| !pending.contains(target))
                .and_then(|target| self.members.get(&target))
                .filter(|member| !member.signaled)
            {
                record_adoption_trace(format!(
                    "signal_new({_signal}) skipped member: live={} signaled={} delegated={}",
                    member.process.live,
                    member.signaled,
                    self.delegated.contains(&member.process.identity)
                ));
            }
            for pid in pending {
                let member = self.members.get_mut(&pid).expect("retained member");
                if !member.signaled {
                    let outcome = member.signal(_signal);
                    #[cfg(all(test, target_os = "linux"))]
                    if adoption_trace_target() == Some(pid) {
                        record_adoption_trace(format!("signal_new({_signal}) -> {outcome:?}"));
                    }
                    match outcome {
                        Ok(true) => member.signaled = true,
                        Ok(false) => {}
                        Err(error) => {
                            if self.error.is_none() {
                                self.error = Some(error);
                            }
                        }
                    }
                }
            }
        }

        // Never redeliver a catchable group signal merely because a late
        // member lacks exact process authority. That would re-enter every
        // unchanged TERM handler in the group. Pidfd-capable platforms give
        // late members one exact delivery above; portable/old-kernel cleanup
        // leaves an unpinned late member for the anchored group KILL phase.
    }

    fn signal_all(&mut self, signal: i32) {
        let group_delivered = self.signal_group(signal);
        if !group_delivered {
            signal_pid(self.leader, signal);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let errors = self
                .members
                .values()
                .filter(|member| !self.delegated.contains(&member.process.identity))
                .filter(|member| {
                    !group_delivered
                        || requires_direct_signal_authority(&member.process, self.leader)
                })
                .filter_map(|member| {
                    let outcome = member.signal(signal);
                    #[cfg(all(test, target_os = "linux"))]
                    if adoption_trace_target() == Some(member.process.pid) {
                        record_adoption_trace(format!("signal_all({signal}) -> {outcome:?}"));
                    }
                    outcome.err()
                })
                .collect::<Vec<_>>();
            for error in errors {
                self.record_error(error);
            }
        }
    }

    /// Decide anew whether members outside the leader's process group, as the
    /// last walk saw them, refuse this teardown.
    ///
    /// Platforms without pidfds cannot signal such a member safely, so it only
    /// goes away by itself. Many do within milliseconds: a tool's telemetry
    /// logger, say. So only a member that outlasts the whole teardown fails the
    /// call, together with anything it left running.
    ///
    /// Fail closed as the call's error (not a suppressed incomplete outcome):
    /// an unpinned member must never be delivered unsafely, and the caller must
    /// handle the refusal explicitly. The refusal travels the deferred-error
    /// channel via `merge_authority_errors`; it must not set the incomplete
    /// atomic, which would rewrite the caller's explicit failure into a global
    /// 125. Genuine teardown failures still fail closed through
    /// `decide_after_cleanup` and the stop-owned-sessions verifiers. The
    /// refusal names the unpinned members so a caller can say which process
    /// outlived its command instead of reporting a bare failure.
    #[cfg_attr(any(target_os = "linux", target_os = "android"), allow(dead_code))]
    fn judge_unpinned(&mut self) {
        let unpinned = self
            .current
            .values()
            .filter(|process| requires_direct_signal_authority(process, self.leader))
            .collect::<Vec<_>>();
        self.escaped = unpinned.iter().map(|process| process.pid).collect();
        self.authority_error =
            (!unpinned.is_empty()).then(|| unpinned_survivor_error(unpinned.into_iter()));
    }

    /// The members in `processes` that the previous walk saw outside the
    /// leader's group; see [`Self::escaped`].
    #[cfg_attr(any(target_os = "linux", target_os = "android"), allow(dead_code))]
    fn escaped_identities(&self, processes: &[ProcessInfo]) -> Vec<ProcessIdentity> {
        processes
            .iter()
            .filter(|process| process.live && self.escaped.contains(&process.pid))
            .map(|process| process.identity.clone())
            .collect()
    }

    fn note_survivors(&mut self) {
        if self.authority_error.is_some() {
            // The refusal already explains the outcome: delivery was never
            // attempted, so no bounded SIGKILL ran and claiming survivors
            // would both misdescribe the run and suppress the refusal into
            // CleanupIncomplete instead of surfacing it as the call's error.
            return;
        }
        let current_live = self.current.values().any(|process| process.live);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let retained_live = self.members.values().any(|member| member.process.live);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let retained_live = false;
        if current_live || retained_live {
            // Name the survivors: a bare "survived" gives a flake hunter no
            // way to tell a genuinely unkilled member from a stale live flag
            // or an adopted foreign identity.
            let current_pids = self
                .current
                .values()
                .filter(|process| process.live)
                .map(|process| process.pid.to_string())
                .collect::<Vec<_>>()
                .join(",");
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let retained_pids = self
                .members
                .values()
                .filter(|member| member.process.live)
                .map(|member| member.process.pid.to_string())
                .collect::<Vec<_>>()
                .join(",");
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let retained_pids = String::new();
            self.record_error(std::io::Error::other(format!(
                "owned subprocesses survived bounded SIGKILL cleanup (leader={} current=[{current_pids}] retained=[{retained_pids}]){}",
                self.leader,
                self.survivor_details(),
            )));
        } else if self.error.is_none() {
            self.record_error(std::io::Error::other(
                "could not verify owned subprocess cleanup",
            ));
        }
    }

    /// One `; pid: ...` clause per live survivor, read fresh from procfs so
    /// the failure names its own cause (unsignalable, mid-exit, blocked in
    /// the kernel, or already gone by the time of the report). Purely
    /// diagnostic: it runs after the outcome is decided and never changes it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn survivor_details(&self) -> String {
        let mut details = String::new();
        for (index, (pid, start)) in self.live_survivors().into_iter().enumerate() {
            if index == SURVIVOR_DETAIL_LIMIT {
                details.push_str("; ...");
                break;
            }
            details.push_str("; ");
            details.push_str(&survivor_detail(pid, start));
        }
        details
    }

    /// Every process the latest walk (or pidfd refresh) still saw live: its
    /// PID with the start tick that pins its identity. A set of pairs, not a
    /// map by PID, so a stale identity can never hide a live one.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn live_survivors(&self) -> std::collections::BTreeSet<(u32, Option<u64>)> {
        self.current
            .values()
            .chain(self.members.values().map(|member| &member.process))
            .filter(|process| process.live)
            .map(|process| (process.pid, process.identity.start))
            .collect()
    }

    /// Portable snapshots carry no per-process state worth re-reading.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn survivor_details(&self) -> String {
        String::new()
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn take_members(&mut self) -> Vec<OwnedMember> {
        std::mem::take(&mut self.members).into_values().collect()
    }
}

/// Survivors described in one cleanup failure. A runaway fork tree must not
/// turn the error into a long procfs walk or a screen-filling line; the
/// first few name the cause, and the pid lists still name every survivor.
#[cfg(any(target_os = "linux", target_os = "android"))]
const SURVIVOR_DETAIL_LIMIT: usize = 4;

/// `PF_EXITING` in the procfs stat `flags` field: the task has entered
/// `do_exit` and is releasing its resources but is not yet a zombie.
#[cfg(any(target_os = "linux", target_os = "android"))]
const PF_EXITING: u64 = 0x4;

/// Describe one cleanup survivor from a fresh procfs read. `start` is the
/// identity the cleanup observed; a different start tick means the PID now
/// names another process, so the survivor itself is gone.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn survivor_detail(pid: u32, start: Option<u64>) -> String {
    let stat = match read_proc_stat(Path::new(&format!("/proc/{pid}/stat"))) {
        Ok(stat) => stat,
        Err(error) if proc_process_vanished(&error) => return format!("{pid}: gone"),
        Err(error) => return format!("{pid}: unreadable ({error})"),
    };
    // Only reads that never wait on the target: a survivor is often stuck in
    // the kernel, and `cmdline` (or anything else that reads its memory)
    // takes its mmap lock, which such a task may hold for good, hanging the
    // report. The cwd link takes no such lock and names the work the
    // survivor was doing (a suite's temporary tree, a repository).
    let read = |name: &str| {
        let mut bytes = Vec::new();
        File::open(format!("/proc/{pid}/{name}"))
            .and_then(|file| file.take(64 * 1024).read_to_end(&mut bytes))
            .ok()
            .map(|_| String::from_utf8_lossy(&bytes).into_owned())
    };
    let status = read("status");
    let wchan = read("wchan");
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
    format_survivor(
        pid,
        start,
        &stat,
        status.as_deref(),
        wchan.as_deref(),
        cwd.as_deref(),
    )
}

/// The procfs evidence about one process that both the dying check and the
/// failure report read, parsed in one place so the two cannot disagree.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct ProcEvidence<'a> {
    /// Stat fields from the state letter (procfs field 3) on.
    fields: Vec<&'a [u8]>,
    status: Option<&'a str>,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl<'a> ProcEvidence<'a> {
    fn parse(stat: &'a [u8], status: Option<&'a str>) -> Self {
        Self {
            fields: proc_stat_fields(stat).map_or_else(Vec::new, Iterator::collect),
            status,
        }
    }

    fn field(&self, index: usize) -> Option<&str> {
        self.fields
            .get(index)
            .and_then(|field| std::str::from_utf8(field).ok())
    }

    /// Whether the PID now names a different process than the observed
    /// identity (`start` is the kernel start tick, field 22).
    fn reused(&self, start: Option<u64>) -> bool {
        let observed = self.field(19).and_then(|start| start.parse::<u64>().ok());
        start
            .zip(observed)
            .is_some_and(|(expected, observed)| expected != observed)
    }

    fn exited(&self) -> bool {
        matches!(self.field(0), Some("Z" | "X"))
    }

    fn exiting(&self) -> bool {
        self.field(6)
            .and_then(|flags| flags.parse::<u64>().ok())
            .is_some_and(|flags| flags & PF_EXITING != 0)
    }

    fn status_line(&self, key: &str) -> Option<&str> {
        self.status?
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
    }

    /// Whether a SIGKILL is queued, `None` when status is unreadable.
    /// SIGKILL is signal 9, bit 8 of the hex masks; the thread-private and
    /// shared (process-wide) pending sets both count. A group KILL queues
    /// on every thread's private set until the thread acts on it, which an
    /// uninterruptible kernel operation postpones.
    fn sigkill(&self) -> Option<bool> {
        let pending = |key: &str| {
            self.status_line(key)
                .and_then(|mask| u64::from_str_radix(mask, 16).ok())
        };
        let (private, shared) = (pending("SigPnd:")?, pending("ShdPnd:")?);
        Some((private | shared) & (1 << 8) != 0)
    }
}

/// What a fresh procfs read says about a member the KILL phase still saw
/// live.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    /// Gone, a zombie, or its PID now names another process.
    Dead,
    /// Not yet a zombie, but a KILL is queued or the task is already in
    /// `do_exit`, so it is expected to die once the kernel finishes its
    /// current operation. Evidence for waiting, never for certifying: the
    /// walks still have to see it gone.
    Dying,
    /// Nothing proves it will die: it may never have received the KILL
    /// (for example a setuid member this user may not signal), or its
    /// state could not be read.
    Live,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn survivor_fate(pid: u32, start: Option<u64>) -> Fate {
    #[cfg(test)]
    if let Some(fate) = KILL_DYING_FATES.with(|fates| fates.borrow_mut().pop_front()) {
        return fate;
    }
    let stat = match read_proc_stat(Path::new(&format!("/proc/{pid}/stat"))) {
        Ok(stat) => stat,
        Err(error) if proc_process_vanished(&error) => return Fate::Dead,
        Err(_) => return Fate::Live,
    };
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok();
    fate_from(start, &stat, status.as_deref())
}

/// Classify one survivor. Unreadable or unparsable evidence is `Live`:
/// only positive proof of death or of a queued KILL may extend cleanup.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn fate_from(start: Option<u64>, stat: &[u8], status: Option<&str>) -> Fate {
    let evidence = ProcEvidence::parse(stat, status);
    if evidence.fields.is_empty() {
        Fate::Live
    } else if evidence.reused(start) || evidence.exited() {
        Fate::Dead
    } else if evidence.exiting() || evidence.sigkill() == Some(true) {
        Fate::Dying
    } else {
        Fate::Live
    }
}

/// Render the procfs evidence for one survivor. Every field answers one
/// question about why SIGKILL did not finish it: `uid` (real, effective,
/// saved) whether this user may signal it at all, `sigkill=pending` whether
/// a KILL is queued but not yet acted on, `exiting` whether it is already
/// tearing down, `state`/`wchan` where it is blocked, and `comm`/`cwd` what
/// it is. Unparsable input degrades to `?` fields rather than hiding the
/// survivor.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn format_survivor(
    pid: u32,
    start: Option<u64>,
    stat: &[u8],
    status: Option<&str>,
    wchan: Option<&str>,
    cwd: Option<&Path>,
) -> String {
    let evidence = ProcEvidence::parse(stat, status);
    if evidence.reused(start) {
        return format!("{pid}: reused");
    }
    let field = |index: usize| evidence.field(index).unwrap_or("?");
    let comm = stat
        .iter()
        .position(|byte| *byte == b'(')
        .zip(stat.windows(2).rposition(|part| part == b") "))
        .filter(|(open, close)| open < close)
        .map_or_else(
            || "?".to_owned(),
            |(open, close)| String::from_utf8_lossy(&stat[open + 1..close]).into_owned(),
        );
    let uid = evidence.status_line("Uid:").map_or_else(
        || "?".to_owned(),
        |uids| {
            uids.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(",")
        },
    );
    let sigkill = match evidence.sigkill() {
        Some(true) => "pending",
        Some(false) => "none",
        None => "?",
    };
    let mut detail = format!(
        "{pid}: state={}{} sigkill={sigkill} uid={uid} ppid={} pgid={} sid={} threads={}",
        field(0),
        if evidence.exiting() { " exiting" } else { "" },
        field(1),
        field(2),
        field(3),
        field(17),
    );
    // `0` (or nothing) means the task is running or the kernel hides the
    // symbol; only a real wait channel says something.
    if let Some(wchan) = wchan
        .map(str::trim)
        .filter(|wchan| !wchan.is_empty() && *wchan != "0")
    {
        detail.push_str(&format!(" wchan={wchan}"));
    }
    detail.push_str(&format!(" comm={}", comm.escape_debug()));
    // Unreadable for a task this user may not inspect (another UID) or one
    // whose filesystem state is already released on exit.
    if let Some(cwd) = cwd {
        detail.push_str(&format!(
            " cwd=\"{}\"",
            cwd.to_string_lossy().escape_debug()
        ));
    }
    detail
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PID no process can hold, for tests that insert placeholder owners
    /// into the process-global registries. Parallel tests share those
    /// registries, and a concurrent teardown's straggler sweep hands every
    /// registered leader to `waitid(P_PGID)`: a `u32::MAX - n` placeholder
    /// wraps negative in `pid_t` there and fails that unrelated teardown
    /// with `EINVAL`. Values above the kernel's `PID_MAX_LIMIT` (2^22) but
    /// inside `pid_t` are never allocated, so the sweep sees `ECHILD`.
    fn placeholder_pid(offset: u32) -> u32 {
        i32::MAX as u32 - offset
    }

    #[test]
    fn exited_does_not_treat_a_stopped_child_as_terminal() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "kill -STOP $$; exit 7"])
            .env_remove("BASH_ENV")
            .env_remove("ENV")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = OwnedChild::new(command.spawn().expect("spawn stopped child"));
        let pid = child.child().id();
        let stopped = poll_until(Instant::now() + Duration::from_secs(5), || {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: this registered child remains unreaped; WNOWAIT keeps
            // the stop notification available to the exit probe under test.
            let observed = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    &mut info,
                    libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if observed != 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(
                    (unsafe { info.si_pid() } == pid as i32 && info.si_code == libc::CLD_STOPPED)
                        .then_some(()),
                )
            }
        });
        let premature = exited(child.child());
        // Resume and reap before asserting: a failing regression must never
        // strand its stopped child. OwnedChild also guards earlier unwinds.
        signal_pid(pid, libc::SIGCONT);
        let reaped = wait_child_until(child.child(), Instant::now() + Duration::from_secs(5));
        if let Ok(status) = &reaped {
            child.reaped = Some(*status);
            child.disarm();
        }
        stopped.expect("observe child stop before probing exit");
        assert!(!premature.expect("probe stopped child"));
        assert_eq!(reaped.expect("reap continued child").code(), Some(7));
    }

    #[test]
    fn spawn_retryable_covers_pressure_but_not_permanent_errors() {
        assert!(spawn_retryable(&std::io::Error::from(
            std::io::ErrorKind::WouldBlock
        )));
        assert!(spawn_retryable(&std::io::Error::from_raw_os_error(
            libc::EMFILE
        )));
        assert!(spawn_retryable(&std::io::Error::from_raw_os_error(
            libc::ENFILE
        )));
        assert!(!spawn_retryable(&std::io::Error::from_raw_os_error(
            libc::ENOENT
        )));
        assert!(!spawn_retryable(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn only_a_terminal_lets_the_output_wait_without_a_limit() {
        let _signals = hold_signal_ownership_for_test();
        let limit = |drain, attended| {
            OutputDrainLimit::new(drain, || attended)
                .deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
        };
        assert_eq!(limit(OutputDrain::UntilRead, true), None);
        for (drain, attended) in [
            (OutputDrain::UntilRead, false),
            (OutputDrain::Limited, false),
            (OutputDrain::Limited, true),
        ] {
            let limit = limit(drain, attended).unwrap();
            assert!(limit > READER_LIMIT / 2, "{drain:?}: {limit:?}");
        }
        for drain in [OutputDrain::Briefly, OutputDrain::Discard] {
            let grace = limit(drain, true).unwrap();
            assert!(grace <= Duration::from_secs(1), "{drain:?}: {grace:?}");
        }
        // A relay that failed has nothing to wait for but its own end.
        let mut failed = OutputDrainLimit::new(OutputDrain::UntilRead, || true);
        failed.give_up_reader();
        assert!(failed.deadline.unwrap() <= Instant::now() + Duration::from_secs(1));
    }

    #[test]
    fn only_a_command_that_ended_by_itself_waits_for_its_reader() {
        // Success, failure, Git's fatal error and Git's wrong option.
        for code in [0, 1, 2, 128, 129] {
            let select = |continues| OutputDrain::select(code, continues, false, false);
            assert_eq!(select(false), OutputDrain::UntilRead, "{code}");
            assert_eq!(select(true), OutputDrain::Limited, "{code}");
        }
        for code in [124, 125, 130, 131, 143] {
            let drain = OutputDrain::select(code, false, false, false);
            assert_eq!(drain, OutputDrain::Briefly, "{code}");
        }
        for code in [0, 1, 130] {
            let cut = OutputDrain::select(code, true, false, true);
            assert_eq!(cut, OutputDrain::Briefly, "{code} after a deadline");
            let cancelled = OutputDrain::select(code, true, true, true);
            assert_eq!(cancelled, OutputDrain::Discard, "{code} after a signal");
        }
    }

    #[test]
    fn a_pending_signal_ends_the_wait_and_stays_pending() {
        const HELPER: &str = "DOT_PENDING_SIGNAL_WAIT_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::a_pending_signal_ends_the_wait_and_stays_pending",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{status}");
            return;
        }
        let _signals = hold_signal_ownership_for_test();
        let _blocked = BlockedLaunchSignals::install().unwrap();
        let limit = OutputDrainLimit::new(OutputDrain::UntilRead, || true);
        assert!(!limit.expired());
        // SAFETY: the signal is blocked on this thread, so it stays pending.
        assert_eq!(
            unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGTERM) },
            0
        );
        assert!(limit.expired());
        assert_eq!(received_signal(), Some(libc::SIGTERM));
        // Whoever ends the process still finds it.
        INTERRUPTED.store(0, std::sync::atomic::Ordering::SeqCst);
        record_pending_signal();
        assert_eq!(received_signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn output_relay_backpressure_covers_darwin_full_buffer_errors() {
        // The relay finish marker and records share this classification;
        // Darwin's ENOBUFS/ENOMEM must retry like Linux's EAGAIN or a burst
        // that fills the relay socket reports a healthy relay as failed.
        for code in [libc::EAGAIN, libc::ENOBUFS, libc::ENOMEM] {
            assert!(
                output_relay_backpressure(&std::io::Error::from_raw_os_error(code)),
                "errno {code} is transient relay backpressure"
            );
        }
        for code in [libc::EPIPE, libc::ECONNREFUSED, libc::EBADF, libc::EINTR] {
            assert!(
                !output_relay_backpressure(&std::io::Error::from_raw_os_error(code)),
                "errno {code} is not relay backpressure"
            );
        }
    }

    #[test]
    fn waitid_retryable_covers_only_transient_pressure() {
        assert!(waitid_retryable(&std::io::Error::from_raw_os_error(
            libc::EAGAIN
        )));
        assert!(!waitid_retryable(&std::io::Error::from_raw_os_error(
            libc::ECHILD
        )));
        assert!(!waitid_retryable(&std::io::Error::from_raw_os_error(
            libc::EINVAL
        )));
        assert!(!waitid_retryable(&std::io::Error::from(
            std::io::ErrorKind::Interrupted
        )));
    }

    #[test]
    fn nested_send_retryable_covers_backpressure_and_blips() {
        assert!(nested_send_retryable(&std::io::Error::from(
            std::io::ErrorKind::WouldBlock
        )));
        assert!(nested_send_retryable(&std::io::Error::from(
            std::io::ErrorKind::Interrupted
        )));
        assert!(!nested_send_retryable(&std::io::Error::from_raw_os_error(
            libc::EBADF
        )));
        assert!(!nested_send_retryable(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn stderr_writer_falls_back_when_its_first_primary_send_discovers_failure() {
        const HELPER: &str = "DOT_STDERR_FALLBACK_SEND_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::stderr_writer_falls_back_when_its_first_primary_send_discovers_failure",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "stderr fallback-send helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        use std::io::Write as _;

        // The helper owns the process-wide outward-write-abort latch
        // exclusively: a parallel relay abort would flip this failure-path
        // test onto the cancelled path mid-run (loaded-host flake).
        resume_outward_writes();
        // An unbound sender fails deterministically. A dropped peer's send
        // can still succeed while another thread's forked-not-yet-exec'd
        // child holds the descriptor table open.
        let primary_sender = std::os::unix::net::UnixDatagram::unbound().unwrap();
        primary_sender.set_nonblocking(true).unwrap();
        let (fallback_sender, fallback_receiver) = internal_datagram_pair().unwrap();
        fallback_sender.set_nonblocking(true).unwrap();
        fallback_receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let primary = std::sync::Arc::new(Mutex::new(ProcessOutputChannel {
            sender: primary_sender,
            failed: std::sync::atomic::AtomicBool::new(false),
            used: std::sync::atomic::AtomicBool::new(false),
        }));
        let fallback = std::sync::Arc::new(Mutex::new(ProcessOutputChannel {
            sender: fallback_sender,
            failed: std::sync::atomic::AtomicBool::new(false),
            used: std::sync::atomic::AtomicBool::new(false),
        }));
        let mut writer = ProcessRelayWriter {
            channel: Some(primary.clone()),
            fallback: Some(fallback.clone()),
            target: libc::STDERR_FILENO as u8,
            present_at_entry: true,
            failed: false,
        };

        assert_eq!(writer.write(b"diagnostic").unwrap(), 10);
        let mut packet = [0u8; OUTPUT_RELAY_PAYLOAD_BYTES + 1];
        let received = fallback_receiver.recv(&mut packet).unwrap();
        assert_eq!(&packet[..received], b"\x02diagnostic");
        assert!(
            primary
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .failed
                .load(std::sync::atomic::Ordering::Acquire)
        );
        assert!(
            fallback
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .used
                .load(std::sync::atomic::Ordering::Acquire)
        );
    }

    #[test]
    fn cancelled_primary_send_does_not_poison_the_stderr_fallback() {
        const HELPER: &str = "DOT_CANCELLED_SEND_FALLBACK_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::cancelled_primary_send_does_not_poison_the_stderr_fallback",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "cancelled-send fallback helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        use std::io::Write as _;

        // The helper owns the process-wide outward-write-abort latch
        // exclusively: a parallel relay resume (clear) would erase this
        // test's abort mid-run, and a parallel abort would poison its
        // resumed writes (loaded-host flake).
        resume_outward_writes();
        let (primary_sender, _primary_receiver) = internal_datagram_pair().unwrap();
        primary_sender.set_nonblocking(true).unwrap();
        let (fallback_sender, fallback_receiver) = internal_datagram_pair().unwrap();
        fallback_sender.set_nonblocking(true).unwrap();
        fallback_receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let primary = std::sync::Arc::new(Mutex::new(ProcessOutputChannel {
            sender: primary_sender,
            failed: std::sync::atomic::AtomicBool::new(false),
            used: std::sync::atomic::AtomicBool::new(false),
        }));
        let fallback = std::sync::Arc::new(Mutex::new(ProcessOutputChannel {
            sender: fallback_sender,
            failed: std::sync::atomic::AtomicBool::new(false),
            used: std::sync::atomic::AtomicBool::new(false),
        }));
        let mut writer = ProcessRelayWriter {
            channel: Some(primary.clone()),
            fallback: Some(fallback.clone()),
            target: libc::STDERR_FILENO as u8,
            present_at_entry: true,
            failed: false,
        };

        abort_outward_writes();
        assert!(writer.write_all(b"discarded").is_err());
        resume_outward_writes();
        writer.write_all(b"diagnostic").unwrap();
        let mut packet = [0u8; OUTPUT_RELAY_PAYLOAD_BYTES + 1];
        let received = fallback_receiver.recv(&mut packet).unwrap();
        assert_eq!(&packet[..received], b"\x02diagnostic");
        assert!(
            fallback
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .used
                .load(std::sync::atomic::Ordering::Acquire)
        );
    }

    #[test]
    fn nested_registration_is_session_scoped_and_withdraws_on_private_eof() {
        let (receiver, writer) = internal_datagram_pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        let state = std::sync::Arc::new(std::sync::Mutex::new(NestedControlState::new()));
        let worker = NestedControlWorker::start(receiver, std::process::id(), state.clone());
        let tokens = (0..64)
            .map(|index| format!("{index:064x}"))
            .collect::<Vec<_>>();
        let mut registrations = Vec::new();
        for token in &tokens {
            registrations.push(
                publish_nested_supervisor(&[std::os::fd::AsRawFd::as_raw_fd(&writer)], token)
                    .unwrap()
                    .expect("private registration"),
            );
        }
        poll_until(Instant::now() + Duration::from_secs(1), || {
            let state = state.lock().unwrap_or_else(|error| error.into_inner());
            Ok((state.supervisors.len() == tokens.len()).then_some(()))
        })
        .unwrap();

        let first_token = tokens[0].clone();
        let second_token = tokens[1].clone();
        drop(registrations.remove(0));
        poll_until(Instant::now() + Duration::from_secs(1), || {
            let state = state.lock().unwrap_or_else(|error| error.into_inner());
            Ok((!state.supervisors.contains_key(&first_token)
                && state.supervisors.contains_key(&second_token))
            .then_some(()))
        })
        .unwrap();
        drop(registrations);
        poll_until(Instant::now() + Duration::from_secs(1), || {
            let state = state.lock().unwrap_or_else(|error| error.into_inner());
            Ok(state.supervisors.is_empty().then_some(()))
        })
        .unwrap();
        drop(worker);
    }

    #[test]
    fn nested_registration_tick_budget_yields_without_revoking_valid_sessions() {
        use std::os::fd::AsRawFd as _;

        let (receiver, writer) = internal_datagram_pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        // The burst below queues 128 datagrams before the worker starts.
        // Linux buffers absorb that; macOS defaults return ENOBUFS once
        // the small socket buffer fills. Size both ends for the burst so
        // the test exercises the tick budget, not buffer exhaustion.
        // (Kernels silently clamp; the burst needs well under a megabyte.)
        for socket in [&receiver, &writer] {
            let size: libc::c_int = 512 * 1024;
            let size_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            for option in [libc::SO_RCVBUF, libc::SO_SNDBUF] {
                let result = unsafe {
                    libc::setsockopt(
                        socket.as_raw_fd(),
                        libc::SOL_SOCKET,
                        option,
                        (&size as *const libc::c_int).cast(),
                        size_len,
                    )
                };
                assert_eq!(result, 0, "test socket buffer sizing");
            }
        }
        let mut registrations = Vec::new();
        // Hold every sent end until the burst below converges (like
        // publish_nested_supervisor holds until ACK): closing a copy
        // while its datagram still queues corrupts the pending macOS
        // install (duplicate fd numbers, phantom bytes plus HUP).
        let mut sent_ends = Vec::new();
        for index in 0..128 {
            let (local, parent) = internal_stream_pair().unwrap();
            send_nested_registration_with_pid(
                writer.as_raw_fd(),
                &format!("{index:064x}"),
                parent.as_raw_fd(),
                std::process::id(),
            )
            .unwrap();
            sent_ends.push(parent);
            registrations.push(local);
        }

        let state = std::sync::Arc::new(std::sync::Mutex::new(NestedControlState::new()));
        let worker = NestedControlWorker::start(receiver, std::process::id(), state.clone());
        poll_until(Instant::now() + Duration::from_secs(2), || {
            let state = state.lock().unwrap_or_else(|error| error.into_inner());
            if !state.complete {
                return Err(std::io::Error::other(
                    "valid registration burst revoked nested supervision",
                ));
            }
            Ok((state.supervisors.len() == registrations.len()).then_some(()))
        })
        .unwrap();
        drop(registrations);
        drop(worker);
    }

    #[test]
    fn invalid_nested_control_revokes_every_delegation_hint() {
        let mut session = Session::new(u32::MAX - 31);
        session
            .nested_supervisors
            .insert(u32::MAX - 32, "a".repeat(64));
        session.delegated.insert(ProcessIdentity {
            pid: u32::MAX - 33,
            start: Some(1),
        });
        session.invalidate_nested_control();
        assert!(!session.control_complete);
        assert!(session.nested_supervisors.is_empty());
        assert!(session.delegated.is_empty());
    }

    #[test]
    fn expired_drain_deadline_skips_without_invalidating_nested_control() {
        // A slow snapshot can straddle the phase deadline. The drain
        // must skip that refresh, not permanently poison the session:
        // the hard phase re-drains with a fresh deadline, so skipping
        // only delays genuine-corruption detection by one phase
        // transition instead of failing fully verified cleanup.
        let mut session = Session::new(u32::MAX - 41);
        let boundary = "d".repeat(64);
        let state = std::sync::Arc::new(std::sync::Mutex::new(NestedControlState::new()));
        state
            .lock()
            .unwrap()
            .supervisors
            .insert(boundary.clone(), u32::MAX - 42);
        session.control = Some(state);
        assert!(!session.drain_nested_supervisors(Instant::now() - Duration::from_secs(1)));
        assert!(session.control_complete);
        assert!(session.nested_supervisors.is_empty());
        assert!(session.drain_nested_supervisors(Instant::now() + Duration::from_secs(1)));
        assert!(session.control_complete);
        assert_eq!(
            session.nested_supervisors.get(&(u32::MAX - 42)),
            Some(&boundary)
        );
    }

    #[test]
    fn nested_registration_rejects_a_spoofed_supervisor_pid() {
        use std::os::fd::AsRawFd as _;

        let (receiver, writer) = internal_datagram_pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        let state = std::sync::Arc::new(std::sync::Mutex::new(NestedControlState::new()));
        let worker = NestedControlWorker::start(receiver, std::process::id(), state.clone());
        let (local, parent) = internal_stream_pair().unwrap();
        send_nested_registration_with_pid(
            writer.as_raw_fd(),
            &"c".repeat(64),
            parent.as_raw_fd(),
            std::process::id().saturating_add(1),
        )
        .unwrap();
        // Hold the sent end past the receive below: closing it while its
        // datagram still queues corrupts the pending macOS install.
        let _hold_parent_until_received = parent;

        poll_until(Instant::now() + Duration::from_secs(1), || {
            let state = state.lock().unwrap_or_else(|error| error.into_inner());
            Ok((!state.complete).then_some(()))
        })
        .unwrap();
        assert!(
            state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .supervisors
                .is_empty()
        );
        drop(local);
        drop(worker);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn repeated_observation_keeps_delegation_for_a_live_nested_child() {
        // A delegated child that outlives one grace quantum must keep its
        // delegation: the set is cleared every observation, so if sticky
        // ownership skips the recompute, the next delivery round re-signals
        // a child its nested supervisor already owns (and a slow TERM trap
        // runs twice). The child is a real process so member claiming pins
        // it exactly like production; only its ancestry rows are doctored.
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let child_pid = child.id();
        let child_identity = linux_process_info(child_pid)
            .expect("live child snapshot")
            .identity;
        let leader = 1_000_000u32;
        let supervisor = 1_000_001u32;
        let row = |pid: u32, parent: u32, identity: ProcessIdentity| ProcessInfo {
            pid,
            parent,
            group: leader,
            session: leader,
            live: true,
            identity,
        };
        let snapshot = vec![
            row(
                leader,
                1,
                ProcessIdentity {
                    pid: leader,
                    start: Some(u64::from(leader)),
                },
            ),
            row(
                supervisor,
                leader,
                ProcessIdentity {
                    pid: supervisor,
                    start: Some(u64::from(supervisor)),
                },
            ),
            row(child_pid, supervisor, child_identity.clone()),
        ];
        let mut session = Session::new(leader);
        session
            .nested_supervisors
            .insert(supervisor, "d".repeat(64));
        assert!(!session.observe(&snapshot));
        assert!(
            session.delegated.contains(&child_identity),
            "first observation must delegate the nested child"
        );
        assert!(
            session.members.contains_key(&child_pid),
            "child must be a claimed member so sticky ownership is exercised"
        );
        // Second observation with an identical snapshot (the child is still
        // alive in its TERM trap): delegation must persist so delivery
        // still skips it.
        assert!(!session.observe(&snapshot));
        assert!(
            session.delegated.contains(&child_identity),
            "second observation dropped delegation for a live nested child"
        );
        session.signal_new(libc::SIGTERM);
        assert!(
            !session
                .members
                .get(&child_pid)
                .map(|member| member.signaled)
                .unwrap_or(true),
            "delivery must skip the still-delegated child"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn nested_foreground_child_has_one_nearest_supervisor() {
        const MODE: &str = "DOT_NESTED_FOREGROUND_SUPERVISOR";
        const READY: &str = "DOT_NESTED_FOREGROUND_READY";
        const TERMS: &str = "DOT_NESTED_FOREGROUND_TERMS";
        const TARGET: &str = "DOT_NESTED_FOREGROUND_TARGET";

        if std::env::var_os(MODE).is_some() {
            let signals = Signals::install().unwrap();
            let ready = std::env::var_os(READY).unwrap();
            let terms = std::env::var_os(TERMS).unwrap();
            let target = std::env::var_os(TARGET).unwrap();
            let script = r#"
trap 'printf "15\n" >>"$TERMS"; exit 0' TERM
printf '%s\n' "$$" >"$TARGET"
: >"$READY"
while :; do sleep 0.02; done
"#;
            let mut command = Command::new("sh");
            command
                .arg("-c")
                .arg(script)
                .env("READY", ready)
                .env("TERMS", terms)
                .env("TARGET", target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let end = supervise_child(command, None, |_| Ok(())).unwrap();
            let success = matches!(end, SessionEnd::Interrupted(libc::SIGTERM));
            let code = signals.finish(i32::from(!success));
            std::process::exit(code);
        }

        let scope = dot_test_support::TempDir::new("nested-foreground-owner").unwrap();
        let ready = scope.path().join("ready");
        let terms = scope.path().join("terms");
        let target = scope.path().join("target");
        // Own the freshness precondition explicitly: a reused scope would
        // append a second trap marker (the trap uses `>>`) and a stale
        // ready marker would short-circuit the start poll.
        let _ = std::fs::remove_file(&ready);
        std::fs::write(&terms, b"").unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "cleanup::tests::nested_foreground_child_has_one_nearest_supervisor",
                "--nocapture",
            ])
            .env(MODE, "1")
            .env(READY, &ready)
            .env(TERMS, &terms)
            .env(TARGET, &target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut outer = spawn_owned_session(command).unwrap().into_live().unwrap();
        poll_until(Instant::now() + Duration::from_secs(3), || {
            Ok(ready.exists().then_some(()))
        })
        .unwrap();
        let status = outer.stop(libc::SIGTERM).unwrap();
        assert_eq!(status.code(), Some(128 + libc::SIGTERM));
        assert_eq!(std::fs::read_to_string(&terms).unwrap(), "15\n");
        let target_pid = std::fs::read_to_string(&target)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        assert_eq!(unsafe { libc::kill(target_pid as i32, 0) }, -1);

        let shell_scope = dot_test_support::TempDir::new("nested-shell-foreground-owner").unwrap();
        let shell_ready = shell_scope.path().join("ready");
        let shell_terms = shell_scope.path().join("terms");
        let shell_target = shell_scope.path().join("target");
        // Same freshness precondition as the first scenario above.
        let _ = std::fs::remove_file(&shell_ready);
        std::fs::write(&shell_terms, b"").unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "\"$1\" --exact cleanup::tests::nested_foreground_child_has_one_nearest_supervisor --nocapture; status=$?; exit \"$status\"",
                "nested-shell",
            ])
            .arg(executable)
            .env(MODE, "1")
            .env(READY, &shell_ready)
            .env(TERMS, &shell_terms)
            .env(TARGET, &shell_target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut outer = spawn_owned_session(command).unwrap().into_live().unwrap();
        poll_until(Instant::now() + Duration::from_secs(3), || {
            Ok(shell_ready.exists().then_some(()))
        })
        .unwrap();
        let status = outer.stop(libc::SIGTERM).unwrap();
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        assert_eq!(std::fs::read_to_string(&shell_terms).unwrap(), "15\n");
        let target_pid = std::fs::read_to_string(&shell_target)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        assert_eq!(unsafe { libc::kill(target_pid as i32, 0) }, -1);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn straggler_sweep_tolerates_a_placeholder_leader_registration() {
        // A protected waitable child routes the P_ALL drain into the
        // per-leader straggler sweep, which then visits the placeholder
        // registration another test may hold concurrently. That visit must
        // be a clean no-op, not an `EINVAL` that fails this teardown.
        // Registering the placeholder before the spawn keeps the registry
        // non-empty, so a concurrent reaper can never consume the child
        // before it is protected.
        let control = std::sync::Arc::new(std::sync::Mutex::new(NestedControlState::new()));
        let placeholder = placeholder_pid(51);
        let registration = register_session_boundary(placeholder, &"e".repeat(64), control);
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let protected = StatusChildRegistration::new(child.id());
        poll_until(Instant::now() + Duration::from_secs(5), || {
            exited(&child).map(|done| done.then_some(()))
        })
        .unwrap();
        let result = reap_ready_adopted_zombies(Instant::now() + Duration::from_secs(5));
        // Reap before releasing the registrations: with every registry empty
        // a concurrent test's reaper may consume unowned children.
        let status = child.wait().unwrap();
        unregister_session_boundary(placeholder, registration);
        drop(protected);
        assert!(status.success());
        result.unwrap();
    }

    #[test]
    fn process_registrations_do_not_remove_a_newer_same_pid_owner() {
        let pid = placeholder_pid(17);
        let control = std::sync::Arc::new(std::sync::Mutex::new(NestedControlState::new()));
        let first = register_session_boundary(pid, &"a".repeat(64), control.clone());
        let second = register_session_boundary(pid, &"b".repeat(64), control);
        assert_eq!(
            active_session_boundaries()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&pid)
                .map(std::collections::BTreeMap::len),
            Some(2)
        );
        unregister_session_boundary(pid, first);
        assert_eq!(session_boundary(pid), Some("b".repeat(64)));
        unregister_session_boundary(pid, second);
        assert_eq!(session_boundary(pid), None);

        let first = StatusChildRegistration::new(pid);
        let second = StatusChildRegistration::new(pid);
        drop(first);
        assert!(is_registered_status_child(pid));
        drop(second);
        assert!(!is_registered_status_child(pid));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn retained_status_child_ignores_a_recycled_pid() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let live = linux_process_info(pid).unwrap();
        let Some(tick) = live.identity.start else {
            panic!("procfs row lacks a start tick");
        };
        let registration = StatusChildRegistration::new(pid);
        // Same process, same start tick: still the retained owner.
        assert!(is_retained_status_child(&live));
        // Same PID, different start tick: a recycled impostor that must
        // never inherit the skip.
        let recycled = ProcessInfo {
            pid,
            parent: live.parent,
            group: live.group,
            session: live.session,
            live: true,
            identity: ProcessIdentity {
                pid,
                start: Some(tick.wrapping_add(1)),
            },
        };
        assert!(!is_retained_status_child(&recycled));
        // Portable snapshots carry no start tick: keep the legacy skip.
        let unknown = ProcessInfo {
            identity: ProcessIdentity { pid, start: None },
            ..live.clone()
        };
        assert!(is_retained_status_child(&unknown));
        drop(registration);
        assert!(!is_retained_status_child(&live));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn retained_status_child_skips_when_registration_identity_is_unknown() {
        // Nothing lives at this PID, so registration snapshots no identity.
        let pid = placeholder_pid(23);
        let registration = StatusChildRegistration::new(pid);
        let row = ProcessInfo {
            pid,
            parent: 1,
            group: 1,
            session: 1,
            live: true,
            identity: ProcessIdentity {
                pid,
                start: Some(12345),
            },
        };
        // Unknown stored identity keeps the legacy conservative skip, and
        // the PID-only view is unchanged for the waitid-derived reaper.
        assert!(is_retained_status_child(&row));
        assert!(is_registered_status_child(pid));
        drop(registration);
        assert!(!is_retained_status_child(&row));
        assert!(!is_registered_status_child(pid));
    }

    #[test]
    fn supervisor_owns_sigchld_but_restores_exec_visible_target_policy() {
        const MODE: &str = "DOT_SIGCHLD_SUPERVISOR_MODE";
        const PROBE: &str = "DOT_SIGCHLD_TARGET_PROBE";
        if let Some(expected) = std::env::var_os(PROBE) {
            let expected = expected.to_string_lossy();
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: query-only sigaction writes initialized local storage.
            assert_eq!(
                unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action) },
                0
            );
            if expected == "ignore" {
                assert_eq!(action.sa_sigaction, libc::SIG_IGN);
            } else {
                assert_eq!(action.sa_sigaction, libc::SIG_DFL);
                #[cfg(any(target_os = "linux", target_os = "android"))]
                assert_ne!(action.sa_flags & libc::SA_NOCLDWAIT, 0);
            }
            return;
        }
        if let Some(mode) = std::env::var_os(MODE) {
            let mode = mode.to_string_lossy();
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = if mode == "ignore" {
                libc::SIG_IGN
            } else {
                libc::SIG_DFL
            };
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if mode == "nocldwait" {
                action.sa_flags = libc::SA_NOCLDWAIT;
            }
            // SAFETY: install a valid test-local disposition before ownership.
            assert_eq!(
                unsafe { libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) },
                0
            );
            let signals = Signals::install().unwrap();
            let mut exit = Command::new("sh");
            exit.args(["-c", "exit 42"]);
            assert_eq!(run_foreground_status(exit), 42);
            if mode == "ignore" {
                // SIG_IGN is explicitly retained across exec(2), so verify the
                // authorized target observes the caller's policy.
                let mut probe = Command::new(std::env::current_exe().unwrap());
                probe
                    .args([
                        "--exact",
                        "cleanup::tests::supervisor_owns_sigchld_but_restores_exec_visible_target_policy",
                        "--nocapture",
                    ])
                    .env(PROBE, mode.as_ref());
                assert_eq!(run_foreground_status(probe), 0);
            } else {
                // Linux clears SA_NOCLDWAIT on exec even when SIGCHLD is
                // SIG_DFL. Verify the final child-side handoff restores it;
                // exec itself then applies the kernel's documented policy.
                let child = unsafe { libc::fork() };
                assert!(child >= 0);
                if child == 0 {
                    let restored = unsafe { reset_child_signal_dispositions() }.is_ok();
                    let mut observed: libc::sigaction = unsafe { std::mem::zeroed() };
                    let queried =
                        unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut observed) }
                            == 0;
                    let matches = queried
                        && observed.sa_sigaction == libc::SIG_DFL
                        && observed.sa_flags & libc::SA_NOCLDWAIT != 0;
                    unsafe { libc::_exit(i32::from(!(restored && matches))) };
                }
                let mut status = 0;
                assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
                assert!(libc::WIFEXITED(status));
                assert_eq!(libc::WEXITSTATUS(status), 0);
            }
            assert_eq!(signals.finish(0), 0);
            return;
        }
        for mode in ["ignore", "nocldwait"] {
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            if mode == "nocldwait" {
                continue;
            }
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::supervisor_owns_sigchld_but_restores_exec_visible_target_policy",
                    "--nocapture",
                ])
                .env(MODE, mode)
                .status()
                .unwrap();
            assert!(status.success(), "SIGCHLD mode {mode} failed: {status:?}");
        }
    }

    #[cfg(target_os = "linux")]
    fn adopted_zombie_command(marker: &Path) -> Command {
        let script = r#"
import os
import sys
import time

child = os.fork()
if child == 0:
    grandchild = os.fork()
    if grandchild == 0:
        descriptor = os.open(sys.argv[1], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        os.write(descriptor, f"{os.getpid()}\n".encode("ascii"))
        os.close(descriptor)
        os._exit(0)
    os._exit(0)
os.waitpid(child, 0)
# Give up after 120s; the zombie normally appears within milliseconds.
# If the test died and something else reaped it, this busy wait would
# otherwise spin forever.
deadline = time.monotonic() + 120
while time.monotonic() < deadline:
    try:
        pid = open(sys.argv[1], encoding="ascii").read().strip()
        stat = open(f"/proc/{pid}/stat", encoding="ascii").read()
    except (FileNotFoundError, ValueError):
        continue
    if ") Z " in stat:
        os._exit(0)
os._exit(1)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .arg("-c")
            .arg(script)
            .arg(marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    #[test]
    fn pending_signal_fallback_records_and_consumes_without_sigtimedwait() {
        const HELPER: &str = "DOT_PENDING_FALLBACK_DRAIN_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::pending_signal_fallback_records_and_consumes_without_sigtimedwait",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "pending-fallback drain helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        // Platforms without sigtimedwait (macOS, Android) drain through
        // sigpending plus a SIG_IGN round-trip. Block every handled signal
        // on this thread and target it directly so no other thread can
        // consume or observe the pending instance. The helper process owns
        // the process-wide interrupt latch exclusively: latching a real
        // signal in the shared test binary poisons parallel tests polling
        // `received_signal` (loaded-host flake).
        let _signals = Signals::install().unwrap();
        let _blocked = BlockedLaunchSignals::install().unwrap();
        // SAFETY: the mask above blocks SIGTERM on this thread, so the
        // thread-directed signal stays pending for the drain below.
        assert_eq!(
            unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGTERM) },
            0
        );
        drain_pending_signals_without_sigtimedwait();
        assert_eq!(
            INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst),
            libc::SIGTERM
        );
        // SAFETY: sigpending inspects this thread's mask without blocking.
        unsafe {
            let mut pending: libc::sigset_t = std::mem::zeroed();
            assert_eq!(libc::sigpending(&mut pending), 0);
            assert!(
                libc::sigismember(&pending, libc::SIGTERM) <= 0,
                "fallback drain left SIGTERM pending"
            );
        }
    }

    #[test]
    fn signal_finish_keeps_first_signal_during_a_late_burst() {
        const HELPER: &str = "DOT_SIGNAL_FINISH_BURST_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::signal_finish_keeps_first_signal_during_a_late_burst",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "signal-finalization helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        // A sender can observe the old latch immediately before close and
        // issue one final TERM after restoration. Make that post-boundary
        // delivery harmless; the test is about signals owned by the guard.
        // SAFETY: SIG_IGN is a valid process disposition in this helper.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
        let signals = Signals::install().unwrap();
        // SAFETY: this process installed a handler for this valid signal.
        assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
        assert_eq!(signals.received(), Some(libc::SIGHUP));

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let sender_barrier = barrier.clone();
        let sender = std::thread::spawn(move || {
            sender_barrier.wait();
            while INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst) != SIGNAL_CLOSED {
                // SAFETY: getpid returns this live process and SIGTERM is valid.
                unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
            }
        });
        barrier.wait();
        let code = signals.finish(0);
        sender.join().unwrap();
        assert_eq!(code, 128 + libc::SIGHUP);
    }

    #[test]
    fn signal_guards_serialize_process_wide_ownership() {
        const HELPER: &str = "DOT_SIGNAL_OWNER_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::signal_guards_serialize_process_wide_ownership",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "signal-owner helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let first = Signals::install().unwrap();
        let (attempted_tx, attempted_rx) = std::sync::mpsc::channel();
        let (installed_tx, installed_rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            attempted_tx.send(()).unwrap();
            let guard = Signals::install().unwrap();
            installed_tx.send(()).unwrap();
            drop(guard);
        });
        attempted_rx.recv().unwrap();
        let installed_while_owned = installed_rx
            .recv_timeout(Duration::from_millis(250))
            .is_ok();
        drop(first);
        if !installed_while_owned {
            installed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        second.join().unwrap();
        assert!(
            !installed_while_owned,
            "overlapping guards replaced the process-global signal owner"
        );
    }

    #[test]
    fn process_signal_guard_keeps_handlers_closed_until_exit() {
        const HELPER: &str = "DOT_PROCESS_SIGNAL_OWNER_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::process_signal_guard_keeps_handlers_closed_until_exit",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "process-signal helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let signals = Signals::install_with_restore(false).unwrap();
        // SAFETY: the guard owns both valid handled signals.
        assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
        assert_eq!(signals.finish(0), 128 + libc::SIGHUP);
        // A second signal in the small return-to-terminal-handoff window stays
        // pending instead of invoking a restored default disposition.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
    }

    #[test]
    fn terminal_handoff_preserves_every_post_install_signal_and_cleanup_failure() {
        const HELPER: &str = "DOT_TERMINAL_SIGNAL_HANDOFF_HELPER";
        if let Some(value) = std::env::var_os(HELPER) {
            let value = value.to_string_lossy();
            let (signal, incomplete) = value
                .split_once(':')
                .map(|(signal, incomplete)| {
                    (signal.parse::<i32>().unwrap(), incomplete == "incomplete")
                })
                .unwrap();
            let signals = Signals::install_with_restore(false).unwrap();
            if incomplete {
                CLEANUP_INCOMPLETE.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let code = signals.finish(0);
            exit_process_with_hook(code, |installed| {
                if installed == signal {
                    // SAFETY: the terminal handoff has installed this exact
                    // signal and blocked it on this exact thread. A
                    // thread-directed pending signal proves the final
                    // recheck/unblock path rather than delivery to an
                    // unrelated unblocked test-harness thread.
                    assert_eq!(
                        unsafe { libc::pthread_kill(libc::pthread_self(), signal) },
                        0
                    );
                }
            });
        }

        for signal in HANDLED_SIGNALS {
            for incomplete in [false, true] {
                let value = format!(
                    "{signal}:{}",
                    if incomplete { "incomplete" } else { "complete" }
                );
                let status = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "cleanup::tests::terminal_handoff_preserves_every_post_install_signal_and_cleanup_failure",
                        "--nocapture",
                    ])
                    .env(HELPER, value)
                    .status()
                    .unwrap();
                assert_eq!(
                    status.code(),
                    Some(if incomplete {
                        CLEANUP_INCOMPLETE_STATUS
                    } else {
                        128 + signal
                    }),
                    "terminal handoff lost signal {signal} with incomplete={incomplete}"
                );
            }
        }
    }

    #[test]
    fn snapshot_observes_every_session_when_first_remains_active() {
        let mut children = Vec::new();
        for _ in 0..2 {
            let mut command = Command::new("sleep");
            command.arg("30");
            isolate(&mut command);
            children.push(command.spawn().unwrap());
        }
        let mut sessions: Vec<_> = children
            .iter()
            .map(|child| Session::new(child.id()))
            .collect();
        assert_eq!(
            observe_sessions(&mut sessions, Instant::now() + Duration::from_secs(1)),
            Some(false)
        );
        let observed: Vec<_> = sessions
            .iter()
            .map(|session| session.current.contains_key(&session.leader))
            .collect();
        for child in &mut children {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(observed, [true, true]);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn normal_exit_bounds_attribution_to_one_session_snapshot() {
        const HELPER: &str = "DOT_SESSION_LEASE_FAST_PATH_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::normal_exit_bounds_attribution_to_one_session_snapshot",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "session-lease helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        // The pin is exactly one bounded session snapshot per strict stop,
        // not zero: the earlier zero-snapshot pin encoded the P_PGID-ECHILD
        // probe, which strace proved vacuous (ECHILD matches neither the
        // retained zombie nor any live unstopped child under WSTOPPED-only
        // options, so the snapshot line was dead code and real survivors
        // skipped discovery). Soundness requires verifying the session;
        // detached leaf tools bypass the probe with zero snapshots. Speed
        // is enforced by the timing gate, not by this count.
        reset_global_process_snapshot_calls();
        let result = supervise_session(Command::new("true"), None, |_| Ok(())).unwrap();

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        assert_eq!(
            global_process_snapshot_calls(),
            1,
            "normal exit must take exactly one session snapshot"
        );

        if Path::new("/usr/bin/git").is_file() {
            reset_global_process_snapshot_calls();
            let mut git = Command::new("/usr/bin/git");
            git.arg("--version");
            let output =
                run_session_output(git, None, COMMAND_CAPTURE_LIMIT_BYTES, LingerPolicy::Strict)
                    .unwrap();
            assert!(output.status.success());
            assert_eq!(
                global_process_snapshot_calls(),
                1,
                "captured Git exit must take exactly one session snapshot"
            );
        }
    }

    #[test]
    fn lease_survives_env_clear_until_a_pipe_holding_descendant_exits() {
        let mut command = Command::new(dot_test_support::bash());
        command
            .args(["-c", "(/bin/sleep 30) & exit 0", "lease-env-clear"])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        isolate(&mut command);
        let mut lease = SessionLease::install(&mut command).unwrap();
        let mut child = command.spawn().unwrap();
        let registration =
            register_session_boundary(child.id(), &lease.boundary, lease.control_state.clone());
        lease.parent_spawned(child.id(), registration);
        poll_until(Instant::now() + Duration::from_secs(2), || {
            exited(&child).map(|done| done.then_some(()))
        })
        .expect("session leader exited");

        assert!(
            !lease.closed().unwrap(),
            "env_clear discarded the descendant lifetime lease"
        );
        signal_group(child.id(), libc::SIGKILL);
        wait_child_until(&mut child, cleanup_deadline()).unwrap();
        poll_until(cleanup_deadline(), || {
            lease.closed().map(|closed| closed.then_some(()))
        })
        .expect("lease closed after anchored-group teardown");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn escaped_lease_holder_uses_safe_snapshot_cleanup() {
        const HELPER: &str = "DOT_ESCAPED_SESSION_LEASE_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::escaped_lease_holder_uses_safe_snapshot_cleanup",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "escaped-lease helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adopt_descendants().unwrap();
        let scope = dot_test_support::TempDir::new("escaped-session-lease").unwrap();
        let marker = scope.path().join("worker.pid");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "set -m; (trap '' TERM; printf '%s\\n' \"$BASHPID\" >\"$1\"; exec /bin/sleep 30) & while [[ ! -s $1 ]]; do :; done; exit 0",
                "escaped-session-lease",
            ])
            .arg(&marker)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        reset_global_process_snapshot_calls();

        let result = supervise_session(command, None, |_| Ok(())).unwrap();
        let pid = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        assert!(
            global_process_snapshot_calls() >= 2,
            "an open descendant lease bypassed safe process discovery"
        );
        // SAFETY: the fixture wrote its positive PID; signal zero only probes.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn detach_policy_leaves_short_lived_in_group_holder_running() {
        const HELPER: &str = "DOT_DETACH_IN_GROUP_LEAK_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::detach_policy_leaves_short_lived_in_group_holder_running",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "detach in-group-leak helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adopt_descendants().unwrap();
        let scope = dot_test_support::TempDir::new("detach-in-group-leak").unwrap();
        let marker = scope.path().join("holder.pid");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "(printf '%s\\n' \"$BASHPID\" >\"$1\"; exec /bin/sleep 5) & while [[ ! -s $1 ]]; do :; done; exit 0",
                "detach-in-group-leak",
            ])
            .arg(&marker)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        reset_global_process_snapshot_calls();

        let result = supervise_session_detached(command, None, |_| Ok(())).unwrap();
        let pid = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        assert_eq!(
            global_process_snapshot_calls(),
            0,
            "a detached open-lease holder must skip host-wide discovery entirely"
        );
        let process = linux_process_info(pid).expect("leaked holder identity");
        assert!(
            process.live,
            "detach policy unexpectedly stopped the in-group lease holder"
        );
        // SAFETY: the fixture wrote its positive PID; the holder is a
        // test-owned sleep this helper reaps so no stray process survives.
        let holder = pid as i32;
        assert_eq!(unsafe { libc::kill(holder, libc::SIGKILL) }, 0);
        let member = OwnedMember::claim(&process)
            .unwrap()
            .expect("stable leaked holder identity");
        assert!(
            reap_owned(
                vec![vec![member]],
                Instant::now() + Duration::from_secs(3),
                wait_member,
            )[0],
            "leaked test holder was not reaped"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn strict_policy_kills_short_lived_in_group_holder_without_discovery() {
        const HELPER: &str = "DOT_STRICT_IN_GROUP_KILL_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::strict_policy_kills_short_lived_in_group_holder_without_discovery",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "strict in-group-kill helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adopt_descendants().unwrap();
        let scope = dot_test_support::TempDir::new("strict-in-group-kill").unwrap();
        let marker = scope.path().join("holder.pid");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "(printf '%s\\n' \"$BASHPID\" >\"$1\"; exec /bin/sleep 5) & while [[ ! -s $1 ]]; do :; done; exit 0",
                "strict-in-group-kill",
            ])
            .arg(&marker)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        reset_global_process_snapshot_calls();

        let result = supervise_session(command, None, |_| Ok(())).unwrap();
        let pid = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        // The kill plus bounded verify absorbs the holder with at most two
        // snapshots (enumerate + confirm) instead of the discovery loop;
        // the pin is that the holder dies (ESRCH below) without repeated
        // host-wide discovery.
        let snapshots = global_process_snapshot_calls();
        assert!(
            snapshots <= 2,
            "the retained-group kill plus bounded verify must absorb an in-group holder without repeated host-wide discovery (took {snapshots} snapshots)"
        );
        // SAFETY: the fixture wrote its positive PID; signal zero only probes.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn strict_policy_absorbs_kill_verify_timeout_without_discovery() {
        const HELPER: &str = "DOT_STRICT_KILL_TIMEOUT_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::strict_policy_absorbs_kill_verify_timeout_without_discovery",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "strict kill-timeout helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        struct ResetKillVerifyTimeout;
        impl Drop for ResetKillVerifyTimeout {
            fn drop(&mut self) {
                FORCE_KILL_VERIFY_TIMEOUT.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }

        adopt_descendants().unwrap();
        FORCE_KILL_VERIFY_TIMEOUT.store(true, std::sync::atomic::Ordering::SeqCst);
        let _reset = ResetKillVerifyTimeout;
        let scope = dot_test_support::TempDir::new("strict-kill-timeout").unwrap();
        let marker = scope.path().join("holder.pid");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "(printf '%s\\n' \"$BASHPID\" >\"$1\"; exec /bin/sleep 5) & while [[ ! -s $1 ]]; do :; done; exit 0",
                "strict-kill-timeout",
            ])
            .arg(&marker)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        reset_global_process_snapshot_calls();

        let result = supervise_session(command, None, |_| Ok(())).unwrap();
        let pid = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        // The injected verify timeout simulates a loaded-host slow death;
        // two session snapshots (enumerate + confirm) plus snapshot-free
        // direct polls must still absorb the holder without the full
        // discovery path.
        let snapshots = global_process_snapshot_calls();
        assert!(
            snapshots <= 2,
            "a kill verify timeout must not trigger repeated host-wide discovery (took {snapshots} snapshots)"
        );
        // SAFETY: the fixture wrote its positive PID; signal zero only probes.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn strict_policy_verifies_a_group_kill_whose_lease_closed_early() {
        // A SIGKILLed holder closes its files, and so the lease, before it
        // becomes a zombie. On a starved host a lone probe could still see it
        // live and fall back to repeated host-wide discovery; every group
        // kill must instead resolve through the bounded retained-group verify.
        const HELPER: &str = "DOT_STRICT_KILL_CLOSED_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::strict_policy_verifies_a_group_kill_whose_lease_closed_early",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "strict kill-closed helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        struct ResetKillVerifyClosed;
        impl Drop for ResetKillVerifyClosed {
            fn drop(&mut self) {
                FORCE_KILL_VERIFY_CLOSED.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }

        adopt_descendants().unwrap();
        FORCE_KILL_VERIFY_CLOSED.store(true, std::sync::atomic::Ordering::SeqCst);
        let _reset = ResetKillVerifyClosed;
        let scope = dot_test_support::TempDir::new("strict-kill-closed").unwrap();
        let marker = scope.path().join("holder.pid");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "(printf '%s\\n' \"$BASHPID\" >\"$1\"; exec /bin/sleep 5) & while [[ ! -s $1 ]]; do :; done; exit 0",
                "strict-kill-closed",
            ])
            .arg(&marker)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        reset_global_process_snapshot_calls();
        RETAINED_GROUP_KILL_VERIFIES.store(0, std::sync::atomic::Ordering::SeqCst);

        let result = supervise_session(command, None, |_| Ok(())).unwrap();
        let pid = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        assert_eq!(
            RETAINED_GROUP_KILL_VERIFIES.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a group kill whose lease closed early skipped the retained-group verify"
        );
        let snapshots = global_process_snapshot_calls();
        assert!(
            snapshots <= 2,
            "an early-closed group kill must not trigger repeated host-wide discovery (took {snapshots} snapshots)"
        );
        // SAFETY: the fixture wrote its positive PID; signal zero only probes.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    fn only_a_walk_that_saw_a_live_member_leaves_time_to_drain_it() {
        let full = Duration::from_millis(20);
        assert_eq!(walk_pause(0), full);
        for consecutive_empty in [1, 2] {
            let pause = walk_pause(consecutive_empty);
            if cfg!(target_os = "macos") {
                assert!(pause < full / 10, "{pause:?}");
            } else {
                assert_eq!(pause, full);
            }
        }
    }

    /// The shorter pause must not cost a walk. The third, confirming one is not
    /// recorded, and a busy host can add a refused walk before these.
    #[test]
    #[cfg(target_os = "macos")]
    fn normal_completion_still_takes_two_counted_walks() {
        GRACE_WALK_RESULTS.with(|results| results.borrow_mut().clear());
        let status = run_session_status(Command::new("/usr/bin/true"), LingerPolicy::Strict);
        assert_eq!(status, 0);
        let results = GRACE_WALK_RESULTS.with(|results| results.borrow().clone());
        assert!(results.ends_with(&[Some(true); 2]), "{results:?}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn early_closed_group_kill_with_a_moved_survivor_still_discovers() {
        // The verify must not certify a session whose holder left the
        // retained group: the group SIGKILL cannot have reached it, so the
        // moved survivor still forces full discovery, which stops it.
        const HELPER: &str = "DOT_STRICT_KILL_CLOSED_MOVED_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::early_closed_group_kill_with_a_moved_survivor_still_discovers",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "strict kill-closed moved helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        struct ResetKillVerifyClosed;
        impl Drop for ResetKillVerifyClosed {
            fn drop(&mut self) {
                FORCE_KILL_VERIFY_CLOSED.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }

        adopt_descendants().unwrap();
        FORCE_KILL_VERIFY_CLOSED.store(true, std::sync::atomic::Ordering::SeqCst);
        let _reset = ResetKillVerifyClosed;
        let scope = dot_test_support::TempDir::new("strict-kill-closed-moved").unwrap();
        let marker = scope.path().join("holder.pid");
        let mut command = Command::new(dot_test_support::bash());
        // Job control gives the background holder its own process group
        // inside the session, outside the leader's retained group.
        command
            .args([
                "-c",
                "set -m; (printf '%s\\n' \"$BASHPID\" >\"$1\"; exec /bin/sleep 5) & while [[ ! -s $1 ]]; do :; done; exit 0",
                "strict-kill-closed-moved",
            ])
            .arg(&marker)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        reset_global_process_snapshot_calls();
        RETAINED_GROUP_KILL_VERIFIES.store(0, std::sync::atomic::Ordering::SeqCst);

        let _ = supervise_session(command, None, |_| Ok(()));
        let pid = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();

        assert_eq!(
            RETAINED_GROUP_KILL_VERIFIES.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the early-closed group kill skipped the retained-group verify"
        );
        let snapshots = global_process_snapshot_calls();
        assert!(
            snapshots > 2,
            "a moved-group survivor must force full discovery (took {snapshots} snapshots)"
        );
        // SAFETY: the fixture wrote its positive PID; signal zero only probes.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn group_kill_verify_partitions_session_members() {
        let row = |pid, group, session, live| ProcessInfo {
            pid,
            parent: 1,
            group,
            session,
            live,
            identity: ProcessIdentity {
                pid,
                start: Some(u64::from(pid)),
            },
        };
        let processes = vec![
            row(10, 5, 5, true),
            row(11, 9, 5, true),
            row(12, 5, 5, false),
            row(13, 5, 7, true),
        ];
        let (retained, moved) = partition_session_members(&processes, 5, 5);
        assert_eq!(
            retained.iter().map(|member| member.pid).collect::<Vec<_>>(),
            vec![10]
        );
        assert!(moved, "live moved-group row must force discovery");
        let (retained, moved) = partition_session_members(&processes[..1], 5, 5);
        assert_eq!(retained.len(), 1);
        assert!(!moved);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn group_kill_verify_waits_out_real_deaths() {
        let mut sleeper = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = sleeper.id();
        let member = linux_process_info(pid).expect("live sleeper identity");
        assert!(member.live);
        assert!(!retained_member_dead(&member));
        assert!(
            !wait_retained_members_dead(&[&member], Instant::now() + Duration::from_millis(50)),
            "a live member must outlast a short direct-wait budget"
        );
        // A mismatched start tick reads as PID reuse: the probed member
        // is gone even though its PID slot is occupied.
        let stale = ProcessInfo {
            pid: member.pid,
            parent: member.parent,
            group: member.group,
            session: member.session,
            live: true,
            identity: ProcessIdentity {
                pid,
                start: Some(member.identity.start.unwrap().wrapping_add(1)),
            },
        };
        assert!(retained_member_dead(&stale));
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        assert!(retained_member_dead(&member));
        assert!(wait_retained_members_dead(
            &[&member],
            Instant::now() + Duration::from_secs(5)
        ));
        assert!(wait_retained_members_dead(&[], Instant::now()));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn normal_exit_does_not_claim_a_detached_closed_lease_descendant() {
        const HELPER: &str = "DOT_NORMAL_DETACHED_SUCCESS_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::normal_exit_does_not_claim_a_detached_closed_lease_descendant",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "normal detached-success helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let scope = dot_test_support::TempDir::new("closed-lease-normal").unwrap();
        let marker = scope.path().join("descendant.pid");
        let script = r#"
import os
import subprocess
import sys

child = subprocess.Popen(
    ["/bin/sleep", "30"],
    start_new_session=True,
    close_fds=True,
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
with open(sys.argv[1], "w", encoding="ascii") as output:
    output.write(f"{child.pid}\n")
os._exit(0)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .arg("-c")
            .arg(script)
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        reset_global_process_snapshot_calls();
        let result = supervise_session(command, None, |_| Ok(())).unwrap();
        let pid = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let process = linux_process_info(pid).expect("detached descendant identity");
        let member = OwnedMember::claim(&process)
            .unwrap()
            .expect("stable detached descendant identity");

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        assert!(
            process.live,
            "normal success unexpectedly claimed the detached descendant"
        );
        // Exactly one bounded session snapshot: the detached descendant
        // owns its session, so the probe verifies and correctly ignores
        // it. The earlier zero pin cited the P_PGID filter, which strace
        // proved vacuous (see normal_exit_bounds_attribution_to_one_session_snapshot).
        assert_eq!(
            global_process_snapshot_calls(),
            1,
            "normal exit must take exactly one session snapshot"
        );
        // The descendant outlives any loaded-host supervision by far, so its
        // liveness above proves normal success left it alone rather than that
        // it had not exited yet. Stop it through the pinned identity.
        assert!(member.signal(libc::SIGKILL).unwrap());
        assert!(
            reap_owned(
                vec![vec![member]],
                Instant::now() + Duration::from_secs(3),
                wait_member,
            )[0],
            "detached fixture was not reaped after SIGKILL"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn closed_lease_escaped_descendant_is_still_owned_on_cancellation() {
        const HELPER: &str = "DOT_CLOSED_LEASE_CANCEL_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::closed_lease_escaped_descendant_is_still_owned_on_cancellation",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "closed-lease cancellation helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adopt_descendants().unwrap();
        let signals = Signals::install().unwrap();
        let scope = dot_test_support::TempDir::new("closed-lease-cancel").unwrap();
        let marker = scope.path().join("descendant.pid");
        let leader_stderr = scope.path().join("leader.stderr");
        let script = r#"
import faulthandler
import os
import subprocess
import sys
import time

# Name a crash on the captured stderr, should this leader ever die early.
faulthandler.enable()

child = subprocess.Popen(
    # Longer than the 6s settle below: a genuine cancellation
    # survivor must still be live when the window ends, so natural
    # expiry can never mask a real ownership miss.
    ["/bin/sleep", "10"],
    start_new_session=True,
    close_fds=True,
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
with open(sys.argv[1], "w", encoding="ascii") as output:
    output.write(f"{child.pid} {os.getpid()}\n")
# Only the cancellation ends this leader, and a sender that panics
# never sends it. Give up after at least 300s, five times the 60s
# that the cancelled supervision gets.
for _ in range(300):
    time.sleep(1)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .arg("-c")
            .arg(script)
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(File::create(&leader_stderr).unwrap()));
        // The fixture's descendant and leader PIDs, once both are written.
        fn fixture_pids(marker: &Path) -> Option<(u32, u32)> {
            let text = std::fs::read_to_string(marker).ok()?;
            let mut pids = text.split_whitespace().filter(|pid| valid_pid(pid));
            Some((pids.next()?.parse().ok()?, pids.next()?.parse().ok()?))
        }
        let marker_for_signal = marker.clone();
        let sender = std::thread::spawn(move || {
            // The fixture creates the marker before writing the PIDs, so
            // existence alone races the write: signal only once the marker
            // carries both.
            let (descendant, leader) = poll_until(Instant::now() + Duration::from_secs(2), || {
                Ok(fixture_pids(&marker_for_signal))
            })
            .unwrap();
            // Arm before the signal, so every teardown walk records what it
            // decided about the escaped descendant. A failure then names the
            // ownership check that missed it.
            arm_adoption_trace(descendant);
            // Only a live leader makes this a cancellation: one that already
            // exited completed normally, which by design leaves its
            // own-session descendants running. Record which one this was,
            // with the cause of an early exit (WNOWAIT keeps the status for
            // the supervisor).
            let leader_at_signal = linux_process_info(leader);
            // SAFETY: siginfo is initialized; waitid writes only this local.
            let early_exit = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let waited = libc::waitid(
                    libc::P_PID,
                    leader,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                );
                (waited == 0 && info.si_pid() != 0).then(|| (info.si_code, info.si_status()))
            };
            // SAFETY: this helper process owns an installed SIGTERM handler.
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
            (leader_at_signal, early_exit)
        });

        reset_global_process_snapshot_calls();
        let started = Instant::now();
        let result = supervise_session(command, None, |_| Ok(())).unwrap();
        let elapsed = started.elapsed();
        let snapshots = global_process_snapshot_calls();
        let (leader_at_signal, early_exit) = sender.join().unwrap();
        // Tells the two ways to an interrupted result apart: cancellation
        // walks the process table at least three times, while a leader that
        // exited first takes normal completion's single-snapshot fast path.
        let path_detail = || {
            // An empty trace means no teardown walk ran at all (normal
            // completion's fast path), which is a finding in itself.
            let trace = adoption_trace();
            let trace = if trace.is_empty() {
                "(no teardown walk ran)".to_string()
            } else {
                trace.join("\n  ")
            };
            format!(
                "leader when signaled: {leader_at_signal:?}; leader exit before the signal \
                 (si_code, si_status): {early_exit:?}; supervision took {elapsed:?} with \
                 {snapshots} process snapshots; leader stderr: {:?}; adoption trace:\n  {}",
                std::fs::read_to_string(&leader_stderr).unwrap_or_default(),
                trace
            )
        };
        // Teardown takes at most about 40s even with late walks (1s TERM
        // grace, about 1.5s hard phase, then up to three late walks, each
        // starting within the 5s budget, and the 10s dying grace plus at most
        // two such walks), so 60s leaves room for a loaded host while waiting
        // out the 300s fixture still fails.
        assert!(
            elapsed < Duration::from_secs(60),
            "cancelled supervision took {elapsed:?}"
        );
        let (pid, _) = fixture_pids(&marker).unwrap();
        let pid = i32::try_from(pid).unwrap();
        // A zombie is already dead: signal-zero still succeeds until
        // the (possibly loaded) reaper collects it, so only a live
        // process counts as a cancellation survivor.
        fn live_descendant(pid: i32) -> bool {
            let Ok(pid) = u32::try_from(pid) else {
                return false;
            };
            std::fs::read(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| {
                    let delimiter = stat.windows(2).rposition(|window| window == b") ")?;
                    stat.get(delimiter + 2).copied()
                })
                .is_some_and(|state| !matches!(state, b'Z' | b'X' | b'x'))
        }
        // Re-sample after the settle: the pre-loop sample is stale the
        // moment a slow death lands inside the window (a loaded-host
        // flake), and asserting on it fails a correctly killed
        // descendant.
        let mut survived = live_descendant(pid);
        let deadline = Instant::now() + Duration::from_secs(6);
        while survived && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            survived = live_descendant(pid);
        }

        assert!(
            matches!(result, SessionEnd::Interrupted(libc::SIGTERM)),
            "{result:?}; {}",
            path_detail()
        );
        // On failure, dump the survivor's state: a live `sleep`
        // proves a genuine discovery miss, while any other command
        // proves PID reuse between the kill and the sample.
        let survivor_detail = || {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .unwrap_or_else(|_| "<unreadable>".to_string());
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
                .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', " "))
                .unwrap_or_else(|_| "<unreadable>".to_string());
            format!("stat={stat} cmdline={cmdline}; {}", path_detail())
        };
        assert!(
            !survived,
            "closed-FD escaped descendant survived cancellation: {}",
            survivor_detail()
        );
        drop(signals);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cancellation_owns_cleared_environment_live_direct_adoptees() {
        const HELPER: &str = "DOT_EMPTY_ENV_ADOPTEE_CANCEL_HELPER";
        if std::env::var_os(HELPER).is_none() {
            for environment in ["empty", "nonempty"] {
                let output = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "cleanup::tests::cancellation_owns_cleared_environment_live_direct_adoptees",
                        "--nocapture",
                    ])
                    .env(HELPER, environment)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{environment} cleared-environment adoptee helper failed with {:?}:\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        }

        adopt_descendants().unwrap();
        let signals = Signals::install().unwrap();
        let scope = dot_test_support::TempDir::new("empty-env-live-adoptee").unwrap();
        let marker = scope.path().join("pids");
        let release = scope.path().join("release");
        let script = r#"
import os
import subprocess
import sys
import time

# The orphan clears its environment but keeps inherited descriptors, so
# the session lease remains the one positive parentage proof. Clearing the
# environment AND closing every descriptor would sever every observable tie:
# no sound supervisor can distinguish such a fully-severed orphan from a
# foreign child of an embedded host, so that corner stays unowned rather
# than risk killing foreign processes.
child_environment = {} if sys.argv[3] == "empty" else {"PATH": "/usr/bin:/bin"}
child = subprocess.Popen(
    ["/bin/sleep", "30"],
    env=child_environment,
    start_new_session=True,
    close_fds=False,
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
with open(sys.argv[1], "w", encoding="ascii") as output:
    output.write(f"{os.getpid()} {child.pid}\n")
while not os.path.exists(sys.argv[2]):
    time.sleep(0.001)
os._exit(0)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .arg("-c")
            .arg(script)
            .arg(&marker)
            .arg(&release)
            .arg(std::env::var(HELPER).unwrap())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut retained = None;
        let mut signal_sent = false;
        let result = supervise_session(command, None, |_| {
            if signal_sent || !marker.exists() {
                return Ok(());
            }
            let pids = std::fs::read_to_string(&marker)?;
            let mut pids = pids.split_whitespace();
            let (Some(leader), Some(child)) = (
                pids.next().and_then(|pid| pid.parse::<u32>().ok()),
                pids.next().and_then(|pid| pid.parse::<u32>().ok()),
            ) else {
                // The fixture creates the marker before writing both PIDs;
                // a tick landing in that gap retries instead of failing.
                return Ok(());
            };
            std::fs::write(&release, b"release\n")?;
            poll_until(Instant::now() + Duration::from_secs(2), || {
                let leader_zombie = linux_process_info(leader).is_some_and(|process| !process.live);
                let adopted = linux_process_info(child)
                    .is_some_and(|process| process.live && process.parent == std::process::id());
                Ok((leader_zombie && adopted).then_some(()))
            })?;
            let process = linux_process_info(child)
                .ok_or_else(|| std::io::Error::other("fixture adoptee disappeared"))?;
            retained = OwnedMember::claim(&process)?;
            assert!(retained.is_some(), "fixture adoptee could not be pinned");
            signal_sent = true;
            // SAFETY: this recursive helper owns the installed SIGTERM
            // handler. Thread-directed delivery makes the latch visible
            // before the callback returns to the supervisor.
            let delivered = unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGTERM) };
            if delivered != 0 {
                return Err(std::io::Error::from_raw_os_error(delivered));
            }
            Ok(())
        })
        .unwrap();

        let retained = retained.expect("stable fixture adoptee identity");
        assert!(matches!(result, SessionEnd::Interrupted(libc::SIGTERM)));
        let after = linux_process_info(retained.process.pid);
        assert!(
            !after.as_ref().is_some_and(|process| {
                process.identity == retained.process.identity && process.live
            }),
            "empty-environment direct adoptee remained live when the wrapper returned: {after:?}; pidfd_live={:?}",
            retained.signal(0)
        );
        drop(signals);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn lease_eof_does_not_leave_an_adopted_double_fork_zombie() {
        const HELPER: &str = "DOT_ADOPTED_ZOMBIE_REAP_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::lease_eof_does_not_leave_an_adopted_double_fork_zombie",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "adopted-zombie helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        adopt_descendants().unwrap();
        let scope = dot_test_support::TempDir::new("lease-adopted-zombie").unwrap();
        let marker = scope.path().join("grandchild.pid");
        let script = r#"
import os
import sys

child = os.fork()
if child == 0:
    grandchild = os.fork()
    if grandchild == 0:
        descriptor = os.open(sys.argv[1], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        os.write(descriptor, f"{os.getpid()}\n".encode("ascii"))
        os.close(descriptor)
        os._exit(0)
    while not os.path.exists(sys.argv[1]) or os.path.getsize(sys.argv[1]) == 0:
        pass
    os._exit(0)
os.waitpid(child, 0)
os._exit(0)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .arg("-c")
            .arg(script)
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let result = supervise_session(command, None, |_| Ok(())).unwrap();
        let pid = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let still_present = Path::new(&format!("/proc/{pid}")).exists();
        if still_present {
            // Keep a failing regression from polluting the test process.
            let mut status = 0;
            // SAFETY: a present adopted zombie is our waitable child.
            unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) };
        }

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        assert!(!still_present, "lease EOF bypassed adopted-zombie reaping");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn adopted_zombie_reaping_does_not_wait_for_an_unrelated_status_child() {
        const HELPER: &str = "DOT_ZOMBIE_UNRELATED_STATUS_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::adopted_zombie_reaping_does_not_wait_for_an_unrelated_status_child",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "unrelated-status zombie helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adopt_descendants().unwrap();
        let mut unrelated = Command::new("sleep").arg("30").spawn().unwrap();
        let registration = StatusChildRegistration::new(unrelated.id());
        let scope = dot_test_support::TempDir::new("zombie-unrelated-status").unwrap();
        let marker = scope.path().join("zombie.pid");

        let result = supervise_session(adopted_zombie_command(&marker), None, |_| Ok(())).unwrap();
        let zombie = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        assert!(
            linux_process_info(zombie).is_none(),
            "unrelated live status child blocked adopted-zombie reaping"
        );
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "adopted-zombie reaping disturbed the registered status child"
        );
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
        drop(registration);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn reaper_behind_a_protected_child_reaps_recorded_zombies_without_a_snapshot() {
        const HELPER: &str = "DOT_ZOMBIE_PROTECTED_DRAIN_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::reaper_behind_a_protected_child_reaps_recorded_zombies_without_a_snapshot",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "protected-drain zombie helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adopt_descendants().unwrap();
        let scope = dot_test_support::TempDir::new("zombie-protected-drain").unwrap();
        let marker = scope.path().join("zombie.pid");
        let script = r#"
import os
import sys
import time

child = os.fork()
if child == 0:
    grandchild = os.fork()
    if grandchild == 0:
        with open(sys.argv[1], "w", encoding="ascii") as output:
            output.write(f"{os.getpid()}\n")
        os._exit(0)
    os._exit(0)
os.waitpid(child, 0)
# Give up after 120s; the zombie normally appears within milliseconds.
# If the test died and something else reaped it, this busy wait would
# otherwise spin forever.
deadline = time.monotonic() + 120
while time.monotonic() < deadline:
    try:
        pid = open(sys.argv[1], encoding="ascii").read().strip()
        stat = open(f"/proc/{pid}/stat", encoding="ascii").read()
    except (FileNotFoundError, ValueError):
        continue
    if ") Z " in stat:
        os._exit(0)
os._exit(1)
"#;
        let mut producer = Command::new("/usr/bin/python3")
            .arg("-c")
            .arg(script)
            .arg(&marker)
            .spawn()
            .unwrap();
        assert!(producer.wait().unwrap().success());
        let zombie = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let identity = linux_process_info(zombie)
            .map(|process| process.identity)
            .unwrap();
        record_session_descendant(&identity);

        // A registered waitable child pins waitid(P_ALL) on itself: the
        // reaper cannot advance past it without consuming its status.
        let mut protected = Command::new("true").spawn().unwrap();
        let registration = StatusChildRegistration::new(protected.id());
        let start = Instant::now();
        while !exited(&protected).unwrap() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "protected child never became waitable"
            );
            std::thread::yield_now();
        }

        reset_global_process_snapshot_calls();
        reap_ready_adopted_zombies(Instant::now() + Duration::from_secs(5)).unwrap();
        assert!(
            linux_process_info(zombie).is_none(),
            "recorded zombie behind the protected child was not reaped"
        );
        assert_eq!(
            global_process_snapshot_calls(),
            0,
            "reaper behind a protected child performed a host-wide snapshot"
        );

        protected.wait().unwrap();
        drop(registration);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn portable_snapshot_fallback_reaps_an_adopted_zombie() {
        const HELPER: &str = "DOT_ZOMBIE_PS_FALLBACK_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::portable_snapshot_fallback_reaps_an_adopted_zombie",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "portable-snapshot zombie helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        struct ResetPortableSnapshot;
        impl Drop for ResetPortableSnapshot {
            fn drop(&mut self) {
                FORCE_PROC_SNAPSHOT_UNAVAILABLE.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }

        adopt_descendants().unwrap();
        FORCE_PROC_SNAPSHOT_UNAVAILABLE.store(true, std::sync::atomic::Ordering::SeqCst);
        let _reset = ResetPortableSnapshot;
        let scope = dot_test_support::TempDir::new("zombie-ps-fallback").unwrap();
        let marker = scope.path().join("zombie.pid");

        let result = supervise_session(adopted_zombie_command(&marker), None, |_| Ok(())).unwrap();
        let zombie = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        assert!(
            linux_process_info(zombie).is_none(),
            "the internal ps helper invalidated adopted-zombie ownership"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn portable_snapshot_fails_closed_when_listed_rows_cannot_be_verified() {
        const HELPER: &str = "DOT_PS_ROW_UNAVAILABLE_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::portable_snapshot_fails_closed_when_listed_rows_cannot_be_verified",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "unverifiable-ps-row helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        struct ResetSnapshotFailures;
        impl Drop for ResetSnapshotFailures {
            fn drop(&mut self) {
                FORCE_PROC_SNAPSHOT_UNAVAILABLE.store(false, std::sync::atomic::Ordering::SeqCst);
                FORCE_FALLBACK_PROCESS_INFO_UNAVAILABLE
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }

        FORCE_PROC_SNAPSHOT_UNAVAILABLE.store(true, std::sync::atomic::Ordering::SeqCst);
        FORCE_FALLBACK_PROCESS_INFO_UNAVAILABLE.store(true, std::sync::atomic::Ordering::SeqCst);
        let _reset = ResetSnapshotFailures;
        let mut command = Command::new("sleep");
        command.arg("30");
        isolate(&mut command);
        let mut child = command.spawn().unwrap();

        let result = stop_session(&mut child, libc::SIGTERM);

        assert!(
            result.is_err(),
            "an unverifiable ps snapshot certified subprocess cleanup"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn adopted_zombie_reaper_does_not_steal_another_registered_leader() {
        const HELPER: &str = "DOT_CROSS_BOUNDARY_ZOMBIE_REAP_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::adopted_zombie_reaper_does_not_steal_another_registered_leader",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "cross-boundary zombie helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let mut earlier = spawn_owned_session(Command::new("true"))
            .unwrap()
            .into_live()
            .unwrap();
        poll_until(Instant::now() + Duration::from_secs(2), || {
            earlier.exited().map(|done| done.then_some(()))
        })
        .unwrap();

        let scope = dot_test_support::TempDir::new("cross-boundary-zombie").unwrap();
        let marker = scope.path().join("zombie.pid");
        let script = r#"
import os
import sys
import time

child = os.fork()
if child == 0:
    grandchild = os.fork()
    if grandchild == 0:
        with open(sys.argv[1], "w", encoding="ascii") as output:
            output.write(f"{os.getpid()}\n")
        os._exit(0)
    os._exit(0)
os.waitpid(child, 0)
# Give up after 120s; the zombie normally appears within milliseconds.
# If the test died and something else reaped it, this busy wait would
# otherwise spin forever.
deadline = time.monotonic() + 120
while time.monotonic() < deadline:
    try:
        pid = open(sys.argv[1], encoding="ascii").read().strip()
        stat = open(f"/proc/{pid}/stat", encoding="ascii").read()
    except (FileNotFoundError, ValueError):
        continue
    if ") Z " in stat:
        os._exit(0)
os._exit(1)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .arg("-c")
            .arg(script)
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut later = spawn_owned_session(command).unwrap().into_live().unwrap();
        poll_until(Instant::now() + Duration::from_secs(2), || {
            later.exited().map(|done| done.then_some(()))
        })
        .unwrap();
        let zombie = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();

        assert!(later.stop(libc::SIGTERM).unwrap().success());
        assert!(
            linux_process_info(zombie).is_none(),
            "later boundary left its adopted zombie behind a registered leader"
        );
        assert!(
            earlier.exited().unwrap(),
            "another boundary's registered leader status was stolen"
        );
        assert!(earlier.stop(libc::SIGTERM).unwrap().success());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn adopted_zombie_reaper_proceeds_despite_an_unsettled_launch() {
        const HELPER: &str = "DOT_ZOMBIE_LAUNCH_BARRIER_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::adopted_zombie_reaper_proceeds_despite_an_unsettled_launch",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "zombie launch-barrier helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let scope = dot_test_support::TempDir::new("zombie-launch-barrier").unwrap();
        let marker = scope.path().join("zombie.pid");
        let script = r#"
import os
import sys
import time

child = os.fork()
if child == 0:
    grandchild = os.fork()
    if grandchild == 0:
        with open(sys.argv[1], "w", encoding="ascii") as output:
            output.write(f"{os.getpid()}\n")
        os._exit(0)
    os._exit(0)
os.waitpid(child, 0)
# Give up after 120s; the zombie normally appears within milliseconds.
# If the test died and something else reaped it, this busy wait would
# otherwise spin forever.
deadline = time.monotonic() + 120
while time.monotonic() < deadline:
    try:
        pid = open(sys.argv[1], encoding="ascii").read().strip()
        stat = open(f"/proc/{pid}/stat", encoding="ascii").read()
    except (FileNotFoundError, ValueError):
        continue
    if ") Z " in stat:
        os._exit(0)
os._exit(1)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .arg("-c")
            .arg(script)
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let session = spawn_owned_session(command).unwrap().into_live().unwrap();
        poll_until(Instant::now() + Duration::from_secs(2), || {
            session.exited().map(|done| done.then_some(()))
        })
        .unwrap();
        let zombie = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();

        // An unrelated unsettled launch must neither authorize stealing nor
        // stall the drain: the zombie below is already attributed to this
        // session, so stopping proceeds while the launch is still held.
        let _launch = StatusChildLaunch::begin();
        let mut session = session;
        assert!(session.stop(libc::SIGTERM).unwrap().success());
        drop(_launch);
        assert!(
            linux_process_info(zombie).is_none(),
            "deferred adopted-zombie drain did not finish"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn session_cleanup_does_not_steal_a_registered_status_child() {
        use std::os::unix::process::ExitStatusExt as _;

        const HELPER: &str = "DOT_STATUS_CHILD_OWNERSHIP_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::session_cleanup_does_not_steal_a_registered_status_child",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "status-child ownership helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adopt_descendants().unwrap();
        let mut status_child = Command::new("true").spawn().unwrap();
        let registration = StatusChildRegistration::new(status_child.id());
        poll_until(Instant::now() + Duration::from_secs(2), || {
            exited(&status_child).map(|done| done.then_some(()))
        })
        .unwrap();

        let mut command = Command::new("sleep");
        command.arg("30");
        let mut session = spawn_owned_session(command).unwrap().into_live().unwrap();
        let stopped = session.stop(libc::SIGTERM).unwrap();

        assert_eq!(stopped.signal(), Some(libc::SIGTERM));
        assert!(
            status_child.wait().unwrap().success(),
            "isolated-session cleanup consumed another caller's retained status"
        );
        drop(registration);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn in_flight_status_launch_excludes_unknown_adoptee_without_false_failure() {
        const HELPER: &str = "DOT_STATUS_LAUNCH_OWNERSHIP_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::in_flight_status_launch_excludes_unknown_adoptee_without_false_failure",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "status-launch ownership helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adopt_descendants().unwrap();
        let mut unknown = Command::new("true").spawn().unwrap();
        poll_until(Instant::now() + Duration::from_secs(2), || {
            exited(&unknown).map(|done| done.then_some(()))
        })
        .unwrap();
        let mut command = Command::new("sleep");
        command.arg("30");
        let mut owned = spawn_owned_session(command).unwrap().into_live().unwrap();

        let launch = StatusChildLaunch::begin();
        let processes = process_snapshot(Instant::now() + Duration::from_secs(2)).unwrap();
        let mut observed = Session::new(owned.child().id());
        assert!(!observed.observe_snapshot(&processes));
        assert!(
            observed.error.is_none(),
            "an overlapping registered launch was misclassified as this session"
        );
        assert!(
            !observed.members.contains_key(&unknown.id()),
            "an in-flight status launch lost its potential child to another session"
        );
        drop(launch);

        assert!(unknown.wait().unwrap().success());
        let _ = owned.stop(libc::SIGKILL);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn adopted_zombie_scan_reaps_under_an_overlapping_launch() {
        const HELPER: &str = "DOT_ZOMBIE_LAUNCH_ABA_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::adopted_zombie_scan_reaps_under_an_overlapping_launch",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "zombie launch-epoch helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adopt_descendants().unwrap();
        let scope = dot_test_support::TempDir::new("zombie-launch-aba").unwrap();
        let marker = scope.path().join("zombie.pid");
        let script = r#"
import os
import sys
import time

child = os.fork()
if child == 0:
    grandchild = os.fork()
    if grandchild == 0:
        with open(sys.argv[1], "w", encoding="ascii") as output:
            output.write(f"{os.getpid()}\n")
        os._exit(0)
    os._exit(0)
os.waitpid(child, 0)
# Give up after 120s; the zombie normally appears within milliseconds.
# If the test died and something else reaped it, this busy wait would
# otherwise spin forever.
deadline = time.monotonic() + 120
while time.monotonic() < deadline:
    try:
        pid = open(sys.argv[1], encoding="ascii").read().strip()
        stat = open(f"/proc/{pid}/stat", encoding="ascii").read()
    except (FileNotFoundError, ValueError):
        continue
    if ") Z " in stat:
        os._exit(0)
os._exit(1)
"#;
        let mut producer = Command::new("/usr/bin/python3")
            .arg("-c")
            .arg(script)
            .arg(&marker)
            .spawn()
            .unwrap();
        assert!(producer.wait().unwrap().success());
        let zombie = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();

        // A launch overlapping the whole scan must neither authorize stealing
        // nor stall the pass: every candidate is revalidated against live
        // registrations at reap time, which replaces epoch restarts.
        let _launch = StatusChildLaunch::begin();
        scan_and_reap_unregistered_zombies(Instant::now() + Duration::from_secs(2)).unwrap();
        drop(_launch);
        assert!(
            linux_process_info(zombie).is_none(),
            "an overlapping launch stalled the adopted-zombie drain"
        );
    }

    /// Set when this test binary re-executes itself as the late-TERM
    /// fixture leader ([`late_term_leader`]).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const LATE_TERM_LEADER: &str = "DOT_LATE_TERM_LEADER";
    /// Marker directory shared by the late-TERM fixture processes.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const LATE_TERM_DIR: &str = "DOT_LATE_TERM_DIR";
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const LATE_TERM_TEST: &str =
        "cleanup::tests::graceful_cleanup_signals_the_leader_once_and_a_late_same_group_child";

    /// TERMs received by a late-TERM fixture process. The handler only
    /// counts, which is async-signal-safe.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    static LATE_TERM_SEEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    #[cfg(any(target_os = "linux", target_os = "android"))]
    extern "C" fn count_late_term(_: libc::c_int) {
        LATE_TERM_SEEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn signal_set(signals: &[libc::c_int]) -> libc::sigset_t {
        // SAFETY: both calls initialize and edit a local, owned sigset.
        unsafe {
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut set);
            for signal in signals {
                libc::sigaddset(&mut set, *signal);
            }
            set
        }
    }

    /// Group leader of the late-TERM fixture. On its TERM it forks the
    /// late same-group child with TERM *blocked*, then exits 143 like a
    /// shell whose TERM trap ran.
    ///
    /// A shell fixture cannot do this. A forked subshell starts with TERM
    /// at its default action until its own `trap` runs, so a supervisor
    /// that delivers the late member's one TERM before a starved newborn is
    /// first scheduled kills it silently (the CI flake). A blocked TERM
    /// instead stays pending until the child is ready, and the child never
    /// execs: it inherits the counting handler and waits in `sigsuspend`
    /// immediately, so it needs no startup time inside the grace window.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn late_term_leader(dir: &Path) -> ! {
        use std::os::unix::ffi::OsStrExt as _;

        // SAFETY: installs an async-signal-safe handler that only touches
        // an atomic counter.
        unsafe {
            let mut action = std::mem::zeroed::<libc::sigaction>();
            action.sa_sigaction = count_late_term as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()),
                0
            );
        }
        std::fs::write(dir.join("ready"), b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while LATE_TERM_SEEN.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            if Instant::now() >= deadline {
                std::process::exit(1);
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        // Everything the child touches is prepared before the fork: the
        // leader is multithreaded (libtest), so the child may only make
        // async-signal-safe calls.
        let child_ready =
            std::ffi::CString::new(dir.join("child-ready").as_os_str().as_bytes()).unwrap();
        let child_term =
            std::ffi::CString::new(dir.join("child-term").as_os_str().as_bytes()).unwrap();
        let term = signal_set(&[libc::SIGTERM]);
        // SAFETY: masks TERM on this thread; the fork below copies it. The
        // leader exits right after, so the mask is never restored.
        assert_eq!(
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &term, std::ptr::null_mut()) },
            0
        );
        // SAFETY: the child runs only `late_term_child`, which is
        // async-signal-safe and ends in `_exit`.
        match unsafe { libc::fork() } {
            0 => late_term_child(&child_ready, &child_term),
            pid if pid > 0 => {
                std::fs::write(dir.join("spawned"), pid.to_string()).unwrap();
                let seen = LATE_TERM_SEEN.load(std::sync::atomic::Ordering::SeqCst);
                std::fs::write(dir.join("leader-term"), "TERM\n".repeat(seen)).unwrap();
                std::process::exit(143);
            }
            _ => std::process::exit(1),
        }
    }

    /// Late same-group child, running in the forked copy of the leader:
    /// async-signal-safe calls only. It is born with TERM blocked and the
    /// leader's counting handler installed; `sigsuspend` unblocks and
    /// waits atomically, so a TERM delivered at any point since the fork
    /// reaches the handler.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn late_term_child(ready: &std::ffi::CStr, term: &std::ffi::CStr) -> ! {
        let touch = |path: &std::ffi::CStr| {
            // SAFETY: open/close are async-signal-safe; the path outlives
            // the call.
            unsafe {
                let fd = libc::open(
                    path.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC,
                    0o600,
                );
                if fd >= 0 {
                    libc::close(fd);
                }
            }
        };
        // The counter was copied from the leader, which already saw its
        // own TERM. No TERM can run the handler before `sigsuspend`
        // unblocks it, so this reset cannot lose a delivery.
        LATE_TERM_SEEN.store(0, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: `alarm` bounds an orphaned child (SIGALRM's default
        // action terminates it), and `sigsuspend` with an empty mask
        // atomically unblocks TERM and waits for a handled signal.
        unsafe {
            libc::alarm(30);
            touch(ready);
            let empty = signal_set(&[]);
            while LATE_TERM_SEEN.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                libc::sigsuspend(&empty);
            }
            touch(term);
            libc::_exit(0)
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn graceful_cleanup_signals_the_leader_once_and_a_late_same_group_child() {
        if std::env::var_os(LATE_TERM_LEADER).is_some() {
            late_term_leader(&PathBuf::from(std::env::var_os(LATE_TERM_DIR).unwrap()));
        }
        let scope = dot_test_support::TempDir::new("late-term-child").unwrap();
        let ready = scope.path().join("ready");
        let spawned = scope.path().join("spawned");
        let child_ready = scope.path().join("child-ready");
        let child_term = scope.path().join("child-term");
        let leader_term = scope.path().join("leader-term");
        // The leader is this test binary in its fixture role (see
        // `late_term_leader`): unlike a shell, it can hold the late child's
        // TERM blocked until the child can take it, so the test pins
        // delivery rather than how quickly a newborn is first scheduled.
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", LATE_TERM_TEST, "--nocapture"])
            .env(LATE_TERM_LEADER, "1")
            .env(LATE_TERM_DIR, scope.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        isolate(&mut command);
        let mut child = command.spawn().unwrap();
        poll_until(Instant::now() + Duration::from_secs(10), || {
            Ok(ready.exists().then_some(()))
        })
        .unwrap();

        // Graceful path pins the leader at exit 143 once its handler ran. A
        // KILLed leader (grace lost) dies signaled instead, failing fast
        // here rather than timing out the marker polls below.
        let status = stop_session(&mut child, libc::SIGTERM).expect("graceful stop failed");
        assert_eq!(
            status.code(),
            Some(143),
            "leader was not gracefully TERMed (KILL won the grace?)"
        );

        // The late child is spawned by the leader's handler and signaled by
        // the same stop; poll for the markers instead of asserting them on
        // arrival. On timeout, dump every marker to show how far the chain
        // progressed.
        let marker_states = || {
            format!(
                "leader_term={:?} spawned={:?} child_ready={} child_term={}",
                std::fs::read_to_string(&leader_term).unwrap_or_default(),
                std::fs::read_to_string(&spawned).ok(),
                child_ready.exists(),
                child_term.exists(),
            )
        };
        if poll_until(Instant::now() + Duration::from_secs(10), || {
            Ok(child_ready.exists().then_some(()))
        })
        .is_err()
        {
            panic!(
                "TERM handler did not spawn its late child: {}",
                marker_states()
            );
        }
        if poll_until(Instant::now() + Duration::from_secs(10), || {
            Ok(child_term.exists().then_some(()))
        })
        .is_err()
        {
            panic!(
                "late same-group child did not receive TERM: {}",
                marker_states()
            );
        }
        assert_eq!(
            std::fs::read_to_string(&leader_term)
                .unwrap()
                .lines()
                .count(),
            1,
            "unchanged group leader received TERM more than once"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn no_pidfd_fallback_does_not_reenter_term_for_a_late_group_member() {
        const HELPER: &str = "DOT_NO_PIDFD_LATE_TERM_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::no_pidfd_fallback_does_not_reenter_term_for_a_late_group_member",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "no-pidfd late-TERM helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        struct ResetPidfd;
        impl Drop for ResetPidfd {
            fn drop(&mut self) {
                FORCE_PIDFD_UNAVAILABLE.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }

        FORCE_PIDFD_UNAVAILABLE.store(true, std::sync::atomic::Ordering::SeqCst);
        let _reset = ResetPidfd;
        let scope = dot_test_support::TempDir::new("no-pidfd-late-term").unwrap();
        let ready = scope.path().join("ready");
        let spawned = scope.path().join("spawned");
        let child_ready = scope.path().join("child-ready");
        let child_term = scope.path().join("child-term");
        let leader_term = scope.path().join("leader-term");
        // A single background sleep plus `wait` bounds trap latency to
        // scheduling (see the late-term-child fixture): a `sleep 0.1`
        // fork-exec loop defers the trap by a whole loaded fork-exec
        // chain. `wait` returns immediately on a trapped signal, and the
        // sleeps self-bound the fixture if teardown ever misses them.
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "trap 'printf \"TERM\\n\" >>\"$5\"; if [[ ! -e $2 ]]; then : >\"$2\"; (trap '\"'\"': >\"$4\"; exit 0'\"'\"' TERM; : >\"$3\"; sleep 30 & wait $!) & fi' TERM; : >\"$1\"; sleep 30 & wait $!",
                "no-pidfd-late-term",
            ])
            .arg(&ready)
            .arg(&spawned)
            .arg(&child_ready)
            .arg(&child_term)
            .arg(&leader_term)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        isolate(&mut command);
        let mut child = command.spawn().unwrap();
        poll_until(Instant::now() + Duration::from_secs(2), || {
            Ok(ready.exists().then_some(()))
        })
        .unwrap();

        let _ = stop_session(&mut child, libc::SIGTERM);

        // The late child is spawned by the leader's TERM trap during the
        // stop, so wait for the spawn (loaded hosts flake on an immediate
        // check). Absence of a wrongful redelivery is then proven by a
        // quiet period: any signal sent during the stop is delivered and
        // trapped long before it ends.
        poll_until(Instant::now() + Duration::from_secs(10), || {
            Ok(child_ready.exists().then_some(()))
        })
        .expect("TERM handler did not spawn its late child");
        let quiet_until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < quiet_until {
            assert!(
                !child_term.exists(),
                "portable fallback redelivered TERM to the whole unchanged group"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(&leader_term)
                .unwrap()
                .lines()
                .count(),
            1,
            "portable fallback re-entered the leader TERM handler"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn initial_exact_delivery_does_not_double_signal_a_gap_child() {
        use std::io::Write as _;

        let scope = dot_test_support::TempDir::new("term-gap-child").unwrap();
        let child_ready = scope.path().join("child-ready");
        let child_term = scope.path().join("child-term");
        let leader_term = scope.path().join("leader-term");
        // Leader and child only log TERM, and the SIGKILL that ends them
        // comes last, so a failed poll would leave both running. Each
        // gives up after 6000 rounds (the child's 50ms apart, the
        // leader's once stdin closes): at least 300s, far past this
        // test's few seconds of polls.
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "trap 'printf \"TERM\\n\" >>\"$3\"' TERM; for _ in {1..6000}; do if IFS= read -r line; then (trap 'printf \"TERM\\n\" >>\"$2\"' TERM; : >\"$1\"; for _ in {1..6000}; do sleep 0.05; done) & else sleep 0.05; fi; done",
                "term-gap-child",
            ])
            .arg(&child_ready)
            .arg(&child_term)
            .arg(&leader_term)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        isolate(&mut command);
        let mut child = command.spawn().unwrap();
        let mut session = Session::new(child.id());
        let initial = process_snapshot(Instant::now() + Duration::from_secs(2)).unwrap();
        assert!(!session.observe(&initial));

        child.stdin.as_mut().unwrap().write_all(b"spawn\n").unwrap();
        poll_until(Instant::now() + Duration::from_secs(2), || {
            Ok(child_ready.exists().then_some(()))
        })
        .unwrap();
        session.signal_initial(libc::SIGTERM);
        poll_until(Instant::now() + Duration::from_secs(2), || {
            Ok(leader_term.exists().then_some(()))
        })
        .unwrap();

        let after = process_snapshot(Instant::now() + Duration::from_secs(2)).unwrap();
        assert!(!session.observe(&after));
        session.signal_new(libc::SIGTERM);
        poll_until(Instant::now() + Duration::from_secs(2), || {
            Ok(child_term.exists().then_some(()))
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));

        assert_eq!(
            std::fs::read_to_string(&leader_term)
                .unwrap()
                .lines()
                .count(),
            1,
            "initial leader received more than one TERM"
        );
        assert_eq!(
            std::fs::read_to_string(&child_term)
                .unwrap()
                .lines()
                .count(),
            1,
            "observe-to-delivery gap child received more than one TERM"
        );

        session.signal_all(libc::SIGKILL);
        let pending = session.take_members();
        wait_child_until(&mut child, cleanup_deadline()).unwrap();
        assert!(reap_owned(vec![pending], cleanup_deadline(), wait_member)[0]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn open_lease_from_a_direct_adoptee_is_cleaned_before_success() {
        let scope = dot_test_support::TempDir::new("unattributed-session-lease").unwrap();
        let marker = scope.path().join("worker.pid");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "setsid bash -c 'unset DOT_OWNED_SESSION_BOUNDARY_V1; trap \"\" TERM; printf \"%s\\n\" \"$$\" >\"$1\"; exec /bin/sleep 30' lease-worker \"$1\" & while [[ ! -s $1 ]]; do :; done; exit 0",
                "unattributed-session-lease",
            ])
            .arg(&marker)
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let result = supervise_session(command, None, |_| Ok(())).unwrap();
        let pid = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let identity = linux_process_info(pid).map(|process| process.identity);

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        let deadline = Instant::now() + Duration::from_secs(5);
        while linux_process_info(pid)
            .zip(identity.as_ref())
            .is_some_and(|(process, identity)| process.identity == *identity && process.live)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !linux_process_info(pid)
                .zip(identity.as_ref())
                .is_some_and(|(process, identity)| process.identity == *identity && process.live),
            "self-bounded unattributed lease holder survived its fixture"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn foreign_direct_child_survives_session_teardown() {
        const HELPER: &str = "DOT_FOREIGN_ADOPTEE_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::foreign_direct_child_survives_session_teardown",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "foreign-adoptee helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        struct ForeignChildGuard {
            child: std::process::Child,
        }

        impl Drop for ForeignChildGuard {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        // The helper exclusively owns this process: it is the sole session
        // owner by construction, so epoch-only fallback adoption would claim
        // any unregistered direct child without positive parentage proof. An
        // embedded host (or a test runner) routinely has such foreign
        // children; tearing down one session must never signal them.
        let scope = dot_test_support::TempDir::new("foreign-adoptee").unwrap();
        let terms = scope.path().join("terms");
        let ready = scope.path().join("ready");
        let mut foreign_command = Command::new(dot_test_support::bash());
        foreign_command
            .args([
                "-c",
                "trap 'printf TERM >>\"$1\"' TERM; printf started >\"$2\"; sleep 60",
                "foreign-adoptee",
            ])
            .arg(&terms)
            .arg(&ready)
            .env_remove(SESSION_BOUNDARY_ENV)
            .env_remove(SESSION_LEASE_FDS_ENV)
            .env_remove(SESSION_CONTROL_FDS_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut foreign = ForeignChildGuard {
            child: foreign_command.spawn().unwrap(),
        };
        poll_until(Instant::now() + Duration::from_secs(5), || {
            Ok(ready.exists().then_some(()))
        })
        .unwrap();

        let mut command = Command::new(dot_test_support::bash());
        command
            .args(["-c", "exec /bin/sleep 60", "owned-session"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut owned = spawn_owned_session(command).unwrap().into_live().unwrap();
        let status = owned.stop(libc::SIGTERM).unwrap();
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(status.signal(), Some(libc::SIGTERM));

        assert!(
            !terms.exists(),
            "session teardown signaled a foreign direct child"
        );
        assert!(
            matches!(foreign.child.try_wait(), Ok(None)),
            "session teardown killed a foreign direct child"
        );
    }

    /// Snapshot one process's fd table for lease-proof failure messages.
    /// CI-only mismatches without a local reproduction need the observed
    /// link targets, not just the boolean verdict.
    #[cfg(target_os = "linux")]
    fn lease_debug_fd_targets(pid: u32) -> Vec<String> {
        let mut targets = Vec::new();
        if let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
            for entry in dir.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let target = std::fs::read_link(entry.path())
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_else(|error| format!("<unreadable: {error}>"));
                targets.push(format!("{name}->{target}"));
            }
        }
        targets.sort();
        targets
    }

    #[test]
    #[cfg(unix)]
    fn internal_pairs_set_close_on_exec() {
        use std::os::fd::AsRawFd as _;
        // Pin the CLOEXEC property directly and deterministically (no
        // spawn involved): internal endpoints must never leak into an
        // exec'd child. The lease-proof test below relies on this for
        // its inheriting/plain distinction.
        let (stream_left, stream_right) = internal_stream_pair().unwrap();
        let (dgram_left, dgram_right) = internal_datagram_pair().unwrap();
        for fd in [
            stream_left.as_raw_fd(),
            stream_right.as_raw_fd(),
            dgram_left.as_raw_fd(),
            dgram_right.as_raw_fd(),
        ] {
            assert!(fd >= 3, "internal endpoint aliased stdio: fd {fd}");
            // SAFETY: F_GETFD only reads the descriptor flags.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(
                flags >= 0 && flags & libc::FD_CLOEXEC != 0,
                "internal endpoint fd {fd} lacks close-on-exec (flags {flags})"
            );
        }
    }

    /// A command whose own pre-exec step fails with `EPERM`. Caller steps
    /// run before the launch handshake's PID write, so the registrar sees
    /// only EOF while the spawn carries the real errno.
    fn command_failing_before_handshake() -> Command {
        use std::os::unix::process::CommandExt as _;
        let mut command = Command::new("true");
        // SAFETY: the callback only constructs an error value.
        unsafe {
            command.pre_exec(|| Err(std::io::Error::from_raw_os_error(libc::EPERM)));
        }
        command
    }

    #[test]
    fn pre_handshake_child_failure_reports_the_child_errno() {
        // A latched signal would cancel the launch before it fails.
        let _signals = hold_signal_ownership_for_test();
        match spawn_owned_session(command_failing_before_handshake()) {
            Err(error) => assert_eq!(error.raw_os_error(), Some(libc::EPERM), "{error:?}"),
            Ok(_) => panic!("a failing pre-exec step must fail the session launch"),
        }
        match spawn_owned_child(command_failing_before_handshake()) {
            Err(error) => assert_eq!(error.raw_os_error(), Some(libc::EPERM), "{error:?}"),
            Ok(_) => panic!("a failing pre-exec step must fail the foreground launch"),
        }
    }

    /// A command whose child dies by SIGKILL in its own pre-exec step, before
    /// the launch handshake's PID write. `Command::spawn` takes the closed
    /// exec-status pipe for a successful exec and returns the dead child, so
    /// only the registrar sees the failure, as EOF.
    fn command_killed_before_handshake() -> Command {
        use std::os::unix::process::CommandExt as _;
        let mut command = Command::new("true");
        // SAFETY: raise is async-signal-safe and SIGKILL cannot be blocked.
        unsafe {
            command.pre_exec(|| {
                libc::raise(libc::SIGKILL);
                Ok(())
            });
        }
        command
    }

    #[test]
    fn child_death_before_handshake_reports_the_child_status() {
        // A latched signal would cancel the launch before the child dies.
        let _signals = hold_signal_ownership_for_test();
        let expected = "launched child ended before its handshake (signal: 9 (SIGKILL))";
        match spawn_owned_session(command_killed_before_handshake()) {
            Err(error) => assert_eq!(error.to_string(), expected, "{error:?}"),
            Ok(_) => panic!("a child killed before its handshake must fail the session launch"),
        }
        match spawn_owned_child(command_killed_before_handshake()) {
            Err(error) => assert_eq!(error.to_string(), expected, "{error:?}"),
            Ok(_) => panic!("a child killed before its handshake must fail the foreground launch"),
        }
    }

    #[test]
    fn registrar_failure_outranks_the_child_cancellation() {
        // The child's ECANCELED only answers the registrar's refusal.
        let chosen = originating_launch_error(
            std::io::Error::from_raw_os_error(libc::ENOBUFS),
            std::io::Error::from_raw_os_error(libc::ECANCELED),
        );
        assert_eq!(chosen.raw_os_error(), Some(libc::ENOBUFS));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn session_lease_proof_distinguishes_an_inheriting_child() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt as _;

        struct ReapGuard {
            child: std::process::Child,
        }

        impl Drop for ReapGuard {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        // Spawn the plain child before the lease socket exists: fork
        // copies the parent's descriptor table, so a child forked before
        // the socket exists cannot inherit it through any descriptor-table
        // race with the parallel tests sharing this process. (The writer
        // is additionally CLOEXEC by construction; that property is pinned
        // directly by `internal_pairs_set_close_on_exec` above.)
        let mut plain = ReapGuard {
            child: Command::new("/bin/sleep")
                .arg("30")
                .stdin(Stdio::null())
                .spawn()
                .unwrap(),
        };
        let (_reader, writer) = internal_stream_pair().unwrap();
        let inode = {
            // SAFETY: the writer is a live socket; fstat writes only `stat`.
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe { libc::fstat(writer.as_raw_fd(), &mut stat) },
                0,
                "fstat the lease writer"
            );
            stat.st_ino as u64
        };
        let writer_fd = writer.as_raw_fd();
        let mut inheriting = Command::new("/bin/sleep");
        inheriting.arg("30").stdin(Stdio::null());
        // SAFETY: only async-signal-safe fcntl calls run after fork; the
        // cleared descriptor stays owned here through spawn.
        unsafe {
            inheriting.pre_exec(move || {
                let flags = libc::fcntl(writer_fd, libc::F_GETFD);
                if flags < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(writer_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut inheriting = ReapGuard {
            child: inheriting.spawn().unwrap(),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        poll_until(deadline, || {
            Ok(process_holds_session_lease(inheriting.child.id(), inode).then_some(()))
        })
        .unwrap();
        assert!(
            !process_holds_session_lease(plain.child.id(), inode),
            "a child without the lease descriptor matched the lease proof: pid {} fds {:?} lease socket:[{}] writer fd {}",
            plain.child.id(),
            lease_debug_fd_targets(plain.child.id()),
            inode,
            writer_fd,
        );
        assert!(
            !process_holds_session_lease(u32::MAX - 7, inode),
            "a missing PID matched the lease proof"
        );
        // A child with an owner is no leftover of a session.
        let registration = StatusChildRegistration::new(inheriting.child.id());
        assert!(!process_holds_session_lease(inheriting.child.id(), inode));
        drop(registration);
        // During a launch, a child that runs another program has been started.
        let launch = StatusChildLaunch::begin();
        assert!(!child_may_be_starting(inheriting.child.id()));
        assert!(child_may_be_starting(std::process::id()));
        drop(launch);
        let _ = inheriting.child.kill();
        let _ = inheriting.child.wait();
        let _ = plain.child.kill();
        let _ = plain.child.wait();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn adopted_zombie_reaper_preserves_unrecorded_direct_zombies() {
        // An unregistered direct zombie that no session ever attributed is
        // either foreign (an embedded host's child) or already owned through
        // a retained handle. The reaper must leave its wait status alone;
        // only identities a session actually observed as members may be
        // reaped here.
        let mut foreign = Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        poll_until(Instant::now() + Duration::from_secs(5), || {
            exited(&foreign).map(|done| done.then_some(()))
        })
        .unwrap();
        let control = std::sync::Arc::new(std::sync::Mutex::new(NestedControlState::new()));
        let dummy = placeholder_pid(41);
        let registration = register_session_boundary(dummy, &"f".repeat(64), control);
        reap_ready_adopted_zombies(Instant::now() + Duration::from_secs(5)).unwrap();
        unregister_session_boundary(dummy, registration);
        assert!(
            matches!(foreign.try_wait(), Ok(Some(status)) if status.success()),
            "the adopted-zombie reaper stole an unrecorded direct child"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn same_group_probe_does_not_misattribute_a_foreign_stopped_child() {
        struct StopGuard {
            child: std::process::Child,
        }

        impl Drop for StopGuard {
            fn drop(&mut self) {
                // SAFETY: positive PID, no pointer arguments.
                unsafe {
                    libc::kill(self.child.id() as i32, libc::SIGCONT);
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        // A stopped child outside the probed group must not trigger a
        // host-wide scan: parallel sessions STOP-probe at once, and
        // cross-triggered snapshots exhaust the cleanup budget.
        let foreign = StopGuard {
            child: Command::new("/bin/sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        };
        // SAFETY: positive PID, no pointer arguments.
        unsafe {
            libc::kill(foreign.child.id() as i32, libc::SIGSTOP);
        }
        poll_until(Instant::now() + Duration::from_secs(5), || {
            let stat = std::fs::read(format!("/proc/{}/stat", foreign.child.id()))?;
            Ok(stat.windows(4).any(|word| word == b") T ").then_some(()))
        })
        .unwrap();

        let mut command = Command::new("/bin/true");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut session = spawn_owned_session(command).unwrap().into_live().unwrap();
        poll_until(Instant::now() + Duration::from_secs(5), || {
            session.exited().map(|done| done.then_some(()))
        })
        .unwrap();
        reset_global_process_snapshot_calls();
        let found = normal_completion_needs_discovery(
            session.child().id(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert!(!found, "foreign stopped child misread as a group member");
        assert!(
            global_process_snapshot_calls() <= 1,
            "a foreign stopped child triggered repeated host-wide scans"
        );
        assert!(session.stop(libc::SIGTERM).unwrap().success());
    }

    #[test]
    fn session_shutdown_requires_stable_empty_snapshots() {
        let mut consecutive_empty = 0;

        assert!(!sessions_stably_empty(Some(true), &mut consecutive_empty));
        assert_eq!(consecutive_empty, 1);
        assert!(!sessions_stably_empty(Some(false), &mut consecutive_empty));
        assert_eq!(consecutive_empty, 0);
        assert!(!sessions_stably_empty(Some(true), &mut consecutive_empty));
        assert!(!sessions_stably_empty(None, &mut consecutive_empty));
        assert_eq!(consecutive_empty, 0);
        assert!(!sessions_stably_empty(Some(true), &mut consecutive_empty));
        assert!(sessions_stably_empty(Some(true), &mut consecutive_empty));
    }

    #[test]
    fn kill_verification_shares_the_hard_deadline_while_it_lasts() {
        let now = Instant::now();
        let hard = now + Duration::from_secs(1);

        assert_eq!(kill_verification_deadline(now, hard, 0), Some(hard));
    }

    #[test]
    fn kill_verification_starts_late_walks_until_the_cap() {
        let hard = Instant::now();
        let now = hard + Duration::from_secs(2);

        // Past the hard deadline every walk is late and gets a fresh start
        // budget, whatever the previous walk saw, until the cap is reached.
        for late_attempts in 0..KILL_VERIFY_LATE_ATTEMPTS {
            assert_eq!(
                kill_verification_deadline(now, hard, late_attempts),
                Some(now + COMPLETION_SNAPSHOT_BUDGET)
            );
        }
        assert_eq!(
            kill_verification_deadline(now, hard, KILL_VERIFY_LATE_ATTEMPTS),
            None
        );
    }

    // Stops a TERM-ignoring session whose first supervision tick stalls past
    // the whole TERM grace and KILL window, as a loaded host does when
    // process-table walks overrun the graceful loop, so every post-KILL walk
    // is late. `late_walks` replaces the observations of the first late
    // walks; the rest are real.
    fn stop_starved_session(
        late_walks: &[Option<bool>],
    ) -> (std::io::Result<std::process::ExitStatus>, u32) {
        let (result, pid, _) = stop_starved_session_with_fates(late_walks, true, &[], None);
        (result, pid)
    }

    // Stops a starved session (see `stop_starved_session`) with `fates`
    // replacing the dying grace's procfs reads, requiring every one read.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn stop_starved_session_reading(
        late_walks: &[Option<bool>],
        fates: &[Fate],
    ) -> (std::io::Result<std::process::ExitStatus>, u32) {
        let (result, pid, unused) = stop_starved_session_with_fates(late_walks, true, fates, None);
        assert!(unused.is_empty(), "the dying grace never read {unused:?}");
        (result, pid)
    }

    // As `stop_starved_session`, with `fates` replacing the dying grace's
    // procfs reads (real reads resume once they run out) and `grace`
    // shortening its cap. Also returns the fates left unread.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn stop_starved_session_with_fates(
        late_walks: &[Option<bool>],
        walks_must_run: bool,
        fates: &[Fate],
        grace: Option<Duration>,
    ) -> (std::io::Result<std::process::ExitStatus>, u32, Vec<Fate>) {
        KILL_DYING_FATES.with(|queue| *queue.borrow_mut() = fates.iter().copied().collect());
        KILL_DYING_GRACE_OVERRIDE.with(|cell| cell.set(grace));
        let (result, pid) = stop_starved_session_inner(late_walks, walks_must_run);
        let unused = KILL_DYING_FATES.with(|queue| std::mem::take(&mut *queue.borrow_mut()));
        KILL_DYING_GRACE_OVERRIDE.with(|cell| cell.set(None));
        (result, pid, unused.into())
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn stop_starved_session_with_fates(
        late_walks: &[Option<bool>],
        walks_must_run: bool,
        _fates: &[()],
        _grace: Option<Duration>,
    ) -> (std::io::Result<std::process::ExitStatus>, u32, Vec<()>) {
        let (result, pid) = stop_starved_session_inner(late_walks, walks_must_run);
        (result, pid, Vec::new())
    }

    // `walks_must_run`: every replaced walk must actually run (false when a
    // test queues more walks than the phase may take, to prove it stops).
    fn stop_starved_session_inner(
        late_walks: &[Option<bool>],
        walks_must_run: bool,
    ) -> (std::io::Result<std::process::ExitStatus>, u32) {
        let mut command = Command::new("sh");
        command.args(["-c", "trap '' TERM; exec sleep 30"]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        isolate(&mut command);
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        // Stop only once the TERM trap is in place (the exec'd sleep
        // inherits the ignored disposition); an early TERM would kill the
        // leader before the KILL phase and leave nothing to verify there.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let deadline = Instant::now() + Duration::from_secs(10);
            while std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|comm| comm.trim() != "sleep")
            {
                assert!(Instant::now() < deadline, "fixture never exec'd sleep");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // Register the leader as production sessions do. While this session
        // stalls, its KILLed leader is an unreaped zombie child of the test
        // process; an unregistered one could be reaped by any concurrent
        // test's adopted-zombie sweep, hiding it from this session's walks.
        let _registration = StatusChildRegistration::new(pid);
        let hard_window = Duration::from_millis(GRACE_ATTEMPTS as u64 * GRACE_INTERVAL_MS * 5 / 2);
        let mut stalled = false;
        let mut tick = || {
            if !stalled {
                stalled = true;
                std::thread::sleep(hard_window + Duration::from_millis(200));
            }
            Ok(())
        };
        KILL_PHASE_OBSERVATIONS
            .with(|queue| *queue.borrow_mut() = late_walks.iter().copied().collect());

        let result = stop_session_with_tick(&mut child, libc::SIGTERM, &mut tick);

        let unused = KILL_PHASE_OBSERVATIONS.with(|queue| std::mem::take(&mut *queue.borrow_mut()));
        assert!(stalled, "the starvation stall never ran");
        assert!(
            !walks_must_run || unused.is_empty(),
            "late walks never consumed {unused:?}"
        );
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        (result, pid)
    }

    #[test]
    fn late_walk_that_still_sees_a_killed_member_walks_again() {
        // A member KILLed moments ago can still look live to the first late
        // walk; the loop re-delivers KILL and walks again instead of
        // reporting a session that is about to die as incomplete.
        let (result, pid) = stop_starved_session(&[Some(false)]);

        result.expect("a just-KILLed member seen live once was reported as incomplete");
        // SAFETY: signal zero only probes the reaped fixture PID.
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
    }

    #[test]
    fn one_refused_late_walk_is_tolerated() {
        let (result, _) = stop_starved_session(&[None]);

        result.expect("one refused late walk was reported as incomplete");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn late_walks_stop_at_the_cap_and_report_incomplete_cleanup() {
        // A member still seen live after every late attempt, with nothing
        // proving it will die, is a survivor: the phase ends at the cap and
        // fails closed without spending the dying grace.
        let walks = vec![Some(false); KILL_VERIFY_LATE_ATTEMPTS as usize];
        let (result, _) = stop_starved_session_reading(&walks, &[Fate::Live]);

        let error = result.expect_err("a member live on every late walk still certified cleanup");
        assert!(
            error
                .to_string()
                .contains("survived bounded SIGKILL cleanup"),
            "{error}"
        );
    }

    #[test]
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn late_walks_stop_at_the_cap_and_report_incomplete_cleanup() {
        // Portable builds cannot tell a dying member from a live one, so a
        // member still seen live after every late attempt fails closed.
        let walks = vec![Some(false); KILL_VERIFY_LATE_ATTEMPTS as usize];
        let (result, _) = stop_starved_session(&walks);

        assert!(
            result.is_err(),
            "a member live on every late walk still certified cleanup"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn late_walks_wait_out_a_member_the_kernel_is_still_killing() {
        // The late walks keep seeing a member that has a KILL queued but is
        // still inside an uninterruptible operation (a long fsync, a btrfs
        // lock). Reporting it fails a session that is about to be clean, so
        // the phase waits for it to die and then proves the session empty.
        let walks = vec![Some(false); KILL_VERIFY_LATE_ATTEMPTS as usize];
        let (result, pid) =
            stop_starved_session_reading(&walks, &[Fate::Dying, Fate::Dying, Fate::Dead]);

        result.expect("a member that was still dying was reported as a survivor");
        // SAFETY: signal zero only probes the reaped fixture PID.
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn dying_grace_ends_when_any_survivor_is_not_dying() {
        // A member first seen dying, then without a queued KILL (a new
        // identity, or one this user may not signal), ends the grace at
        // once instead of waiting it out.
        let walks = vec![Some(false); KILL_VERIFY_LATE_ATTEMPTS as usize];
        let (result, _) = stop_starved_session_reading(&walks, &[Fate::Dying, Fate::Live]);

        assert!(
            result.is_err(),
            "a member that is not dying certified cleanup"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn dying_grace_is_bounded() {
        // A member dying for longer than the grace (stuck for good in the
        // kernel) is reported once the grace runs out.
        let walks = vec![Some(false); KILL_VERIFY_LATE_ATTEMPTS as usize];
        // Stay dying for every procfs read the shortened grace can make.
        let fates = vec![Fate::Dying; 10_000];
        let (result, _, unused) =
            stop_starved_session_with_fates(&walks, true, &fates, Some(Duration::from_millis(100)));
        assert!(
            unused.len() < fates.len(),
            "the dying grace never read a fate"
        );

        let error = result.expect_err("a member dying past the grace certified cleanup");
        assert!(
            error
                .to_string()
                .contains("survived bounded SIGKILL cleanup"),
            "{error}"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn dying_grace_deadline_gates_each_walk() {
        // No live member: an empty last walk only needs its confirming walk,
        // but a walk that was not empty has nothing to wait for and stops.
        let sessions = [Session::new(u32::MAX)];
        let mut until = None;
        assert!(dying_grace_deadline(&sessions, Some(true), &mut until).is_some());
        let started = until.expect("the first call starts the grace");
        assert!(dying_grace_deadline(&sessions, Some(false), &mut until).is_none());
        assert!(dying_grace_deadline(&sessions, None, &mut until).is_none());
        assert_eq!(until, Some(started), "the grace was renewed");

        // Past the end only a proof one empty walk short gets its walk.
        let mut until = Some(Instant::now());
        assert!(dying_grace_deadline(&sessions, Some(true), &mut until).is_some());
        assert!(dying_grace_deadline(&sessions, Some(false), &mut until).is_none());
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn dying_grace_is_bounded_across_walks() {
        // Members that die between walks, while every walk still sees one
        // live (a churning session), must not renew the grace: the phase
        // stops once it runs out, with walks still queued.
        let walks = vec![Some(false); 100_000];
        let fates = vec![Fate::Dead; 100_000];
        // More walks than the phase may take: some must stay unrun.
        let (result, _, unused) = stop_starved_session_with_fates(
            &walks,
            false,
            &fates,
            Some(Duration::from_millis(100)),
        );

        assert!(
            unused.len() < fates.len(),
            "the dying grace never read a fate"
        );
        assert!(
            result.is_err(),
            "a session never seen empty certified cleanup"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn dying_grace_is_not_spent_after_a_refused_walk() {
        // A refused final walk is no evidence that the session is empty or
        // dying; the phase stops at the cap without reading any fate.
        let mut walks = vec![Some(false); KILL_VERIFY_LATE_ATTEMPTS as usize - 1];
        walks.push(None);
        let (result, _) = stop_starved_session_reading(&walks, &[]);

        assert!(result.is_err(), "a refused final walk certified cleanup");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn dying_grace_finishes_a_proof_left_one_walk_short() {
        // The member died during the late walks, but the last one was the
        // first empty walk: the proof needs one more walk, not a report of
        // a session that is already clean.
        let mut walks = vec![Some(false); KILL_VERIFY_LATE_ATTEMPTS as usize - 1];
        walks.push(Some(true));
        let (result, _) = stop_starved_session_reading(&walks, &[]);

        result.expect("a proof one empty walk short was reported as incomplete");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn fate_reads_dying_from_a_queued_kill_or_exit() {
        let stat = |state: &str, flags: u64, start: u64| {
            format!("7 (x) {state} 1 7 7 0 -1 {flags} 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0")
        };
        let status = |private: &str, shared: &str| {
            format!("Uid:\t1\t1\t1\t1\nSigPnd:\t{private}\nShdPnd:\t{shared}\n")
        };
        let none = status("0000000000000000", "0000000000000000");
        let queued = status("0000000000000100", "0000000000000000");
        let shared = status("0000000000000000", "0000000000000100");
        let term = status("0000000000004000", "0000000000004000");
        // A queued KILL on either set, or a task already exiting, is dying.
        assert_eq!(
            fate_from(Some(5), stat("D", 0x400100, 5).as_bytes(), Some(&queued)),
            Fate::Dying
        );
        assert_eq!(
            fate_from(Some(5), stat("R", 0x400100, 5).as_bytes(), Some(&shared)),
            Fate::Dying
        );
        assert_eq!(
            fate_from(Some(5), stat("D", 0x400104, 5).as_bytes(), Some(&none)),
            Fate::Dying
        );
        assert_eq!(
            fate_from(Some(5), stat("D", 0x400104, 5).as_bytes(), None),
            Fate::Dying
        );
        // Zombies, dead rows, and recycled PIDs are dead.
        assert_eq!(
            fate_from(Some(5), stat("Z", 0x400104, 5).as_bytes(), Some(&none)),
            Fate::Dead
        );
        assert_eq!(
            fate_from(Some(5), stat("X", 0, 5).as_bytes(), None),
            Fate::Dead
        );
        assert_eq!(
            fate_from(Some(5), stat("S", 0x400100, 6).as_bytes(), Some(&queued)),
            Fate::Dead
        );
        // No queued KILL (only TERM), unreadable status, or an unparsable
        // row prove nothing: live.
        assert_eq!(
            fate_from(Some(5), stat("S", 0x400100, 5).as_bytes(), Some(&term)),
            Fate::Live
        );
        assert_eq!(
            fate_from(Some(5), stat("D", 0x400100, 5).as_bytes(), None),
            Fate::Live
        );
        assert_eq!(fate_from(Some(5), b"7 (x", Some(&queued)), Fate::Live);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn fate_reads_a_real_process_through_its_life() {
        let mut command = Command::new("sleep");
        command.arg("30").stdin(Stdio::null());
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        // Keep a concurrent test's adopted-zombie sweep from reaping the
        // killed fixture before `wait` below.
        let _registration = StatusChildRegistration::new(pid);
        let start = linux_process_info(pid)
            .expect("fixture process identity")
            .identity
            .start;

        assert_eq!(survivor_fate(pid, start), Fate::Live);
        child.kill().unwrap();
        // SIGKILL acts at once on a sleeping task, so it becomes a zombie
        // (dead) without ever being observed dying; the reaped PID is dead.
        let deadline = Instant::now() + Duration::from_secs(10);
        while survivor_fate(pid, start) != Fate::Dead {
            assert!(Instant::now() < deadline, "killed fixture never died");
            std::thread::sleep(Duration::from_millis(5));
        }
        child.wait().unwrap();
        assert_eq!(survivor_fate(pid, start), Fate::Dead);
    }

    #[test]
    fn starved_grace_still_certifies_a_killed_session() {
        // Stall the first supervision tick past the whole TERM grace and
        // KILL window, as a loaded host does when process-table walks
        // overrun the graceful loop. KILL then starts with no shared budget
        // left; teardown must still prove the session empty instead of
        // reporting an already-dead session as incomplete cleanup.
        let mut command = Command::new("sh");
        command.args(["-c", "trap '' TERM; exec sleep 30"]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        isolate(&mut command);
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        // Register the leader as production sessions do. While this session
        // stalls, its KILLed leader is an unreaped zombie child of the test
        // process; an unregistered one could be reaped by any concurrent
        // test's adopted-zombie sweep, hiding it from this session's walks.
        let _registration = StatusChildRegistration::new(pid);
        let hard_window = Duration::from_millis(GRACE_ATTEMPTS as u64 * GRACE_INTERVAL_MS * 5 / 2);
        let mut stalled = false;
        let mut tick = || {
            if !stalled {
                stalled = true;
                std::thread::sleep(hard_window + Duration::from_millis(200));
            }
            Ok(())
        };

        let status = stop_session_with_tick(&mut child, libc::SIGTERM, &mut tick)
            .expect("starved verification reported a dead session as incomplete");

        assert!(stalled, "the starvation stall never ran");
        assert!(
            std::os::unix::process::ExitStatusExt::signal(&status).is_some(),
            "stopped leader exited on its own: {status:?}"
        );
        // SAFETY: signal zero only probes the reaped fixture PID.
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
    }

    #[test]
    fn cleanup_failure_overrides_interrupted_and_timed_out_results() {
        let failed = || Err(std::io::Error::other("injected incomplete cleanup"));
        assert!(matches!(
            end_after_cleanup(failed(), SessionEnd::Interrupted(libc::SIGTERM)),
            SessionEnd::CleanupIncomplete
        ));
        assert!(matches!(
            end_after_cleanup(failed(), SessionEnd::TimedOut),
            SessionEnd::CleanupIncomplete
        ));
    }

    #[test]
    fn cleanup_signal_deadline_and_tick_error_have_one_terminal_precedence() {
        use std::os::unix::process::ExitStatusExt as _;

        const HELPER: &str = "DOT_TERMINAL_PRECEDENCE_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::cleanup_signal_deadline_and_tick_error_have_one_terminal_precedence",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "terminal-precedence helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let signals = Signals::install().unwrap();
        // SAFETY: this helper process exclusively owns the installed handler.
        assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGINT) }, 0);
        poll_until(Instant::now() + Duration::from_secs(1), || {
            Ok(received_signal().map(|_| ()))
        })
        .unwrap();
        let deadline = Some(Instant::now() - Duration::from_millis(1));
        let tick_error = || Some(std::io::Error::other("injected tick failure"));
        let status = std::process::ExitStatus::from_raw(0);

        let interrupted = decide_after_cleanup(Ok(status), deadline, tick_error(), |status| {
            SessionEnd::Exited(status)
        })
        .unwrap();
        assert!(matches!(interrupted, SessionEnd::Interrupted(libc::SIGINT)));
        let incomplete = decide_after_cleanup(
            Err(std::io::Error::other("injected incomplete cleanup")),
            deadline,
            tick_error(),
            SessionEnd::Exited,
        )
        .unwrap();
        assert!(matches!(incomplete, SessionEnd::CleanupIncomplete));
        assert_eq!(signals.finish(0), CLEANUP_INCOMPLETE_STATUS);
    }

    #[test]
    fn deadline_wins_when_observation_tick_crosses_it_with_an_exited_child() {
        for foreground in [false, true] {
            let scope = dot_test_support::TempDir::new(if foreground {
                "foreground-post-tick-deadline"
            } else {
                "session-post-tick-deadline"
            })
            .unwrap();
            let ready = scope.path().join("ready");
            let release = scope.path().join("release");
            let exited = scope.path().join("exited");
            let mut command = Command::new(dot_test_support::bash());
            command
                .args([
                    "-c",
                    ": >\"$1\"; while [[ ! -e $2 ]]; do sleep 0.001; done; : >\"$3\"; exit 0",
                    "post-tick-deadline",
                ])
                .arg(&ready)
                .arg(&release)
                .arg(&exited)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // The deadline must exceed fixture startup: a tick can only
            // release the child after its readiness marker appears, and a
            // loaded host can start Bash slower than a subsecond bound.
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut released = false;
            let mut tick = |_final_pass: bool| {
                if ready.exists() && !released {
                    std::fs::write(&release, b"go")?;
                    released = true;
                }
                if released {
                    while (!exited.exists() || Instant::now() < deadline)
                        && Instant::now() < deadline + Duration::from_secs(1)
                    {
                        std::thread::yield_now();
                    }
                }
                Ok(())
            };
            let end = if foreground {
                supervise_child(command, Some(deadline), &mut tick).unwrap()
            } else {
                supervise_session(command, Some(deadline), &mut tick).unwrap()
            };

            assert!(
                exited.exists(),
                "fixture child did not exit inside the tick"
            );
            assert!(
                matches!(end, SessionEnd::TimedOut),
                "an exit observed after the absolute deadline won for foreground={foreground}"
            );
        }
    }

    #[test]
    fn prelatched_cancellation_does_not_authorize_a_session_launch() {
        const HELPER: &str = "DOT_PRELATCHED_LAUNCH_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::prelatched_cancellation_does_not_authorize_a_session_launch",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "prelatched launch helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let scope = dot_test_support::TempDir::new("cancelled-session-launch").unwrap();
        let side_effect = scope.path().join("launched");
        let signals = Signals::install().unwrap();
        // SAFETY: this test owns the temporary signal handler guard.
        assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
        poll_until(Instant::now() + Duration::from_secs(1), || {
            Ok(received_signal().map(|_| ()))
        })
        .unwrap();

        let mut command = Command::new(dot_test_support::bash());
        command
            .arg("-c")
            .arg(": >\"$1\"")
            .arg("launch")
            .arg(&side_effect);
        let session = spawn_owned_session(command).unwrap();

        assert!(matches!(session, OwnedLaunch::Cancelled(libc::SIGTERM)));
        assert!(
            !side_effect.exists(),
            "cancelled suite crossed the launch barrier"
        );
        assert_eq!(signals.finish(0), 128 + libc::SIGTERM);
    }

    #[test]
    fn signal_after_fork_denies_child_exec_authorization() {
        const HELPER: &str = "DOT_POST_FORK_LAUNCH_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::signal_after_fork_denies_child_exec_authorization",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "post-fork launch helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt as _;
        let scope = dot_test_support::TempDir::new("post-fork-session-launch").unwrap();
        let side_effect = scope.path().join("launched");
        let signals = Signals::install().unwrap();
        // kill(2) only queues the signal: delivery to a parent thread is
        // asynchronous, so the registrar can authorize before the latch
        // lands and the child would exec past a barrier the test then
        // asserts denied it (loaded hosts flake). The pre-exec child
        // therefore waits for an explicit observed-ack before it may
        // request authorization. The latch is sticky, so once the
        // watcher observes the signal the registrar must see it too and
        // observed-before-ready is deterministic.
        let (ack_read, mut ack_write) = internal_stream_pair().unwrap();
        ack_read.set_nonblocking(true).unwrap();
        let watcher = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            while received_signal().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            let _ = ack_write.write_all(&[u8::from(received_signal().is_some())]);
        });
        let ack_fd = ack_read.as_raw_fd();
        let mut command = Command::new(dot_test_support::bash());
        command
            .arg("-c")
            .arg(": >\"$1\"")
            .arg("launch")
            .arg(&side_effect);
        // SAFETY: kill/getppid/read/close/nanosleep are
        // async-signal-safe and touch only stack memory plus the
        // inherited ack descriptor. This callback is registered before
        // the supervisor installs its own, and std runs pre_exec
        // callbacks in registration order, so the authorization
        // handshake cannot proceed until the ack lands.
        unsafe {
            command.pre_exec(move || {
                if libc::kill(libc::getppid(), libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut byte = [0u8; 1];
                let mut waited_ms = 0u32;
                loop {
                    let count = libc::read(ack_fd, byte.as_mut_ptr().cast(), 1);
                    if count == 1 {
                        libc::close(ack_fd);
                        if byte[0] == 1 {
                            return Ok(());
                        }
                        return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
                    }
                    if count == 0 {
                        libc::close(ack_fd);
                        return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
                    }
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if error.raw_os_error() != Some(libc::EAGAIN) {
                        libc::close(ack_fd);
                        return Err(error);
                    }
                    if waited_ms >= 30_000 {
                        libc::close(ack_fd);
                        return Err(std::io::Error::from_raw_os_error(libc::ETIMEDOUT));
                    }
                    let nap = libc::timespec {
                        tv_sec: 0,
                        tv_nsec: 1_000_000,
                    };
                    libc::nanosleep(&nap, std::ptr::null_mut());
                    waited_ms += 1;
                }
            });
        }

        let session = spawn_owned_session(command).unwrap();
        watcher.join().unwrap();
        drop(ack_read);

        assert!(matches!(session, OwnedLaunch::Cancelled(libc::SIGTERM)));
        assert!(
            !side_effect.exists(),
            "child exec crossed denied authorization"
        );
        assert_eq!(signals.finish(0), 128 + libc::SIGTERM);
    }

    #[test]
    fn foreground_signal_after_fork_denies_every_target_exec() {
        const HELPER: &str = "DOT_FOREGROUND_POST_FORK_HELPER";
        if let Some(signal) = std::env::var_os(HELPER) {
            use std::io::Write as _;
            use std::os::fd::AsRawFd as _;
            use std::os::unix::process::CommandExt as _;

            let signal = signal.to_string_lossy().parse::<i32>().unwrap();
            let scope = dot_test_support::TempDir::new("foreground-post-fork").unwrap();
            let marker = scope.path().join("launched");
            let signals = Signals::install().unwrap();
            // kill(2) only queues the signal: delivery to a parent thread is
            // asynchronous, so the registrar can authorize before the latch
            // lands and the child would exec past a barrier the test then
            // asserts denied it (loaded hosts flake). The pre-exec child
            // therefore waits for an explicit observed-ack before it may
            // request authorization. The latch is sticky, so once the
            // watcher observes the signal the registrar must see it too and
            // observed-before-ready is deterministic.
            let (ack_read, mut ack_write) = internal_stream_pair().unwrap();
            ack_read.set_nonblocking(true).unwrap();
            let watcher = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(15);
                while received_signal().is_none() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let _ = ack_write.write_all(&[u8::from(received_signal().is_some())]);
            });
            let ack_fd = ack_read.as_raw_fd();
            let mut command = Command::new(dot_test_support::bash());
            command
                .arg("-c")
                .arg(": >\"$1\"")
                .arg("foreground-launch")
                .arg(&marker);
            // SAFETY: kill/getppid/read/close/nanosleep are
            // async-signal-safe and touch only stack memory plus the
            // inherited ack descriptor. This callback is registered before
            // the supervisor installs its own, and std runs pre_exec
            // callbacks in registration order, so the authorization
            // handshake cannot proceed until the ack lands.
            unsafe {
                command.pre_exec(move || {
                    if libc::kill(libc::getppid(), signal) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let mut byte = [0u8; 1];
                    let mut waited_ms = 0u32;
                    loop {
                        let count = libc::read(ack_fd, byte.as_mut_ptr().cast(), 1);
                        if count == 1 {
                            libc::close(ack_fd);
                            if byte[0] == 1 {
                                return Ok(());
                            }
                            return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
                        }
                        if count == 0 {
                            libc::close(ack_fd);
                            return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
                        }
                        let error = std::io::Error::last_os_error();
                        if error.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        if error.raw_os_error() != Some(libc::EAGAIN) {
                            libc::close(ack_fd);
                            return Err(error);
                        }
                        if waited_ms >= 30_000 {
                            libc::close(ack_fd);
                            return Err(std::io::Error::from_raw_os_error(libc::ETIMEDOUT));
                        }
                        let nap = libc::timespec {
                            tv_sec: 0,
                            tv_nsec: 1_000_000,
                        };
                        libc::nanosleep(&nap, std::ptr::null_mut());
                        waited_ms += 1;
                    }
                });
            }

            let result = supervise_child(command, None, |_| Ok(())).unwrap();
            watcher.join().unwrap();
            drop(ack_read);

            assert!(matches!(result, SessionEnd::Interrupted(observed) if observed == signal));
            assert!(
                !marker.exists(),
                "foreground target crossed denied exec barrier"
            );
            assert_eq!(signals.finish(0), 128 + signal);
            return;
        }

        for signal in HANDLED_SIGNALS {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::foreground_signal_after_fork_denies_every_target_exec",
                    "--nocapture",
                ])
                .env(HELPER, signal.to_string())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "foreground post-fork signal {signal} helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn child_pending_signals_use_default_disposition_before_exec() {
        use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};

        const HELPER: &str = "DOT_CHILD_PENDING_SIGNAL_HELPER";
        if let Some(value) = std::env::var_os(HELPER) {
            let value = value.to_string_lossy();
            let (kind, signal) = value.split_once(':').unwrap();
            let signal = signal.parse::<i32>().unwrap();
            let scope = dot_test_support::TempDir::new("child-pending-signal").unwrap();
            let marker = scope.path().join("execed");
            let signals = Signals::install().unwrap();
            let mut command = Command::new(dot_test_support::bash());
            command
                .arg("-c")
                .arg(": >\"$1\"")
                .arg("child-pending")
                .arg(&marker);
            // SAFETY: pthread_self/pthread_kill are async-signal-safe. The
            // spawning thread blocked every handled signal before fork, so
            // this signal remains pending until the authorization callback
            // restores default dispositions and the original mask.
            unsafe {
                command.pre_exec(move || {
                    let error = libc::pthread_kill(libc::pthread_self(), signal);
                    if error == 0 {
                        Ok(())
                    } else {
                        Err(std::io::Error::from_raw_os_error(error))
                    }
                });
            }
            let end = if kind == "foreground" {
                supervise_child(command, None, |_| Ok(())).unwrap()
            } else {
                supervise_session(command, None, |_| Ok(())).unwrap()
            };

            assert!(
                matches!(end, SessionEnd::Exited(status) if status.signal() == Some(signal)),
                "pending child signal did not retain its default disposition"
            );
            assert!(
                !marker.exists(),
                "pending child signal was erased before exec"
            );
            assert_eq!(signals.finish(0), 0, "child signal polluted parent latch");
            return;
        }

        for kind in ["foreground", "session"] {
            for signal in HANDLED_SIGNALS {
                let output = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "cleanup::tests::child_pending_signals_use_default_disposition_before_exec",
                        "--nocapture",
                    ])
                    .env(HELPER, format!("{kind}:{signal}"))
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{kind} pending child signal {signal} failed with {:?}:\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn old_kernel_without_pidfds_cleans_anchored_group_and_rejects_escape() {
        const HELPER: &str = "DOT_NO_PIDFD_RUNTIME_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::old_kernel_without_pidfds_cleans_anchored_group_and_rejects_escape",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "no-pidfd runtime helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        FORCE_PIDFD_UNAVAILABLE.store(true, std::sync::atomic::Ordering::SeqCst);
        let scope = dot_test_support::TempDir::new("no-pidfd-runtime").unwrap();
        let grouped_pid = scope.path().join("grouped.pid");
        // The same-group descendant ignores TERM, so it gives up on its own
        // after 6000 polls 50ms apart: at least 300s, five times the 60s
        // the supervisor gets below, so waiting it out still fails.
        let mut grouped = Command::new(dot_test_support::bash());
        grouped
            .args([
                "-c",
                "(trap '' TERM; printf '%s\\n' \"$BASHPID\" >\"$1\"; for _ in {1..6000}; do sleep 0.05; done) & while [[ ! -s $1 ]]; do sleep 0.01; done; exit 0",
                "no-pidfd-grouped",
            ])
            .arg(&grouped_pid)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let started = Instant::now();
        let grouped_end = supervise_session(grouped, None, |_| Ok(())).unwrap();
        // Teardown takes at most about 40s even with late walks (1s TERM
        // grace, about 1.5s hard phase, then up to three late walks, each
        // starting within the 5s budget, and the 10s dying grace plus at most
        // two such walks), so 60s leaves room for a loaded host while waiting
        // out the 300s fixture still fails.
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "supervisor took {:?} to kill the TERM-ignoring descendant",
            started.elapsed()
        );
        assert!(matches!(grouped_end, SessionEnd::Exited(status) if status.success()));
        let grouped_pid = std::fs::read_to_string(grouped_pid)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        assert!(
            linux_process_info(grouped_pid).is_none(),
            "same-group no-pidfd descendant remained as an adopted zombie"
        );

        // The escapee must still be alive whenever the supervisor looks for
        // it. A fixed 2s lifetime raced slow process-table walks on a loaded
        // host: once it expired the escape vanished and the session ended
        // cleanly. It now lives until the test releases it or the fixture
        // directory disappears (a failed run drops the TempDir), and gives
        // up on its own after 600 polls 50ms apart (at least 30s; more on a
        // loaded host) so nothing can leak it indefinitely.
        let escaped_pid = scope.path().join("escaped.pid");
        let release = scope.path().join("escaped.release");
        let mut escaped = Command::new(dot_test_support::bash());
        escaped
            .args([
                "-c",
                "setsid bash -c 'trap \"\" TERM; printf \"%s\\n\" \"$$\" >\"$1\"; for _ in {1..600}; do [[ -e $2 || ! -d ${2%/*} ]] && exit 0; sleep 0.05; done' no-pidfd-escaped \"$1\" \"$2\" & while [[ ! -s $1 ]]; do sleep 0.01; done; exit 0",
                "no-pidfd-parent",
            ])
            .arg(&escaped_pid)
            .arg(&release)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let escaped_end = supervise_session(escaped, None, |_| Ok(())).unwrap();
        std::fs::write(&release, b"").unwrap();
        assert!(
            matches!(escaped_end, SessionEnd::CleanupIncomplete),
            "an unpinned session escapee must fail closed"
        );
        let escaped_pid = std::fs::read_to_string(escaped_pid)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        poll_until(Instant::now() + Duration::from_secs(4), || {
            Ok(
                (!linux_process_info(escaped_pid).is_some_and(|process| process.live))
                    .then_some(()),
            )
        })
        .unwrap();
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn four_step_session_escape_is_a_documented_known_limit() {
        // Fresh-review-B P2-3 RISK ACCEPTANCE (not a fix): a descendant
        // that (1) double-forks past an exited intermediate parent,
        // (2) setsids out of the leader's session and group, (3)
        // closes every inherited fd including the lease and capture
        // pipes, and (4) execs with a scrubbed environment is
        // indistinguishable from a legitimate isolated process — so
        // normal completion reports SUCCESS with a live survivor.
        // Killing unprovable adoptees would risk foreign kills in
        // embedded mode, and any census false-positives on test
        // fixtures; the impact stays bounded (a same-uid stray
        // holding no fds, locks, or pipes). This test pins that
        // documented behavior, including the fast path (exactly one
        // session-probe snapshot, no discovery).
        let scope = dot_test_support::TempDir::new("four-step-escape").unwrap();
        let pid_path = scope.path().join("escapee.pid");
        let escaped_path = scope.path().join("escaped");
        let program = r#"
import os
import sys
import time

pid_path, escaped_path = sys.argv[1:]
first = os.fork()
if first == 0:
    second = os.fork()
    if second == 0:
        os.setsid()
        maximum = os.sysconf("SC_OPEN_MAX")
        if not isinstance(maximum, int) or maximum < 3:
            maximum = 65536
        os.closerange(3, maximum)
        with open(escaped_path, "w", encoding="utf-8") as output:
            output.write("escaped")
        with open(pid_path, "w", encoding="utf-8") as output:
            output.write(str(os.getpid()))
        os.execvpe("sleep", ["sleep", "30"], {})
    # The leader must not exit (starting teardown) until the escapee has
    # left the session and closed every fd: otherwise teardown can SIGKILL
    # the still-in-session grandchild before it writes its pidfile, and the
    # pidfile poll below times out (loaded-host flake).
    deadline = time.monotonic() + 10
    while not os.path.exists(escaped_path) and time.monotonic() < deadline:
        time.sleep(0.005)
    os._exit(0)
os.waitpid(first, 0)
os._exit(0)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .args(["-I", "-S", "-c", program])
            .arg(&pid_path)
            .arg(&escaped_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        reset_global_process_snapshot_calls();
        let started = Instant::now();
        let end = supervise_session(command, None, |_| Ok(())).unwrap();
        let snapshots = global_process_snapshot_calls();
        let pid = read_pidfile(&pid_path) as u32;
        let survivor = linux_process_info(pid).is_some_and(|process| process.live);

        assert!(
            matches!(end, SessionEnd::Exited(status) if status.success()),
            "four-step escape must report the documented success, got {end:?}"
        );
        assert_eq!(
            snapshots, 1,
            "four-step escape must take the fast path (one session probe, no discovery)"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "four-step escape completion stalled"
        );
        assert!(
            survivor,
            "four-step escapee did not survive (documented known limit)"
        );
        reap_fixture_daemon(&pid_path);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn normal_success_stops_same_group_descendant_that_closed_every_lease() {
        let scope = dot_test_support::TempDir::new("closed-lease-same-group").unwrap();
        let pid_path = scope.path().join("child.pid");
        let term_path = scope.path().join("child.term");
        let program = r#"
import os
import signal
import sys
import time

pid_path, term_path = sys.argv[1:]
child = os.fork()
if child == 0:
    def stop(_signum, _frame):
        with open(term_path, "a", encoding="utf-8") as output:
            output.write("TERM\n")
        os._exit(0)
    signal.signal(signal.SIGTERM, stop)
    maximum = os.sysconf("SC_OPEN_MAX")
    if not isinstance(maximum, int) or maximum < 3:
        maximum = 65536
    os.closerange(3, maximum)
    # The pidfile is the leader's exit gate, and the exit starts teardown:
    # it must land only once the descendant is fully started (handler
    # installed, lease closed). A pidfile before closerange lets teardown
    # observe an open lease and SIGKILL the group without TERM (flake).
    with open(pid_path, "w", encoding="utf-8") as output:
        output.write(str(os.getpid()))
    # Leak guard only: the TERM marker, not elapsed time, proves teardown
    # stopped this descendant. A short self-bound races a loaded host's
    # teardown (several full process-table scans) and turns a correct
    # TERM into a missed one; SELF-EXIT names a guard that fired.
    time.sleep(30)
    with open(term_path, "a", encoding="utf-8") as output:
        output.write("SELF-EXIT\n")
    os._exit(0)
while not os.path.exists(pid_path):
    time.sleep(0.005)
os._exit(0)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .args(["-I", "-S", "-c", program])
            .arg(&pid_path)
            .arg(&term_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let end = supervise_session(command, None, |_| Ok(())).unwrap();
        let pid = std::fs::read_to_string(&pid_path)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let survivors = live_fixture_processes(&[pid]);
        let survived_return = !survivors.is_empty();
        stop_leaked_fixture(&survivors);

        // No wall-clock bound: teardown latency scales with host load and
        // process-table size (no wall-clock gates in `cargo test`). The
        // marker file is the direct evidence that completion delivered TERM
        // before the descendant's 30s leak guard fired. A regression that
        // waits a shorter time and only then sends TERM is not detected;
        // that is the price of having no wall-clock gate.
        assert!(
            matches!(end, SessionEnd::Exited(status) if status.success()),
            "unexpected same-group completion: {end:?}"
        );
        assert!(
            !survived_return,
            "same-group descendant survived completion"
        );
        assert_eq!(
            std::fs::read_to_string(term_path).ok().as_deref(),
            Some("TERM\n"),
            "same-group descendant was not stopped with TERM"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn normal_success_detects_same_group_grandchild_behind_a_moved_direct_child() {
        let scope = dot_test_support::TempDir::new("split-group-closed-lease").unwrap();
        let parent_pid = scope.path().join("parent.pid");
        let child_pid = scope.path().join("child.pid");
        let parent_term = scope.path().join("parent.term");
        let child_term = scope.path().join("child.term");
        let program = r#"
import os
import signal
import sys
import time

parent_pid, child_pid, parent_term, child_term = sys.argv[1:]
branch = os.fork()
if branch == 0:
    member = os.fork()
    if member == 0:
        def stop_member(_signum, _frame):
            with open(child_term, "a", encoding="utf-8") as output:
                output.write("TERM\n")
            os._exit(0)
        signal.signal(signal.SIGTERM, stop_member)
        maximum = os.sysconf("SC_OPEN_MAX")
        if not isinstance(maximum, int) or maximum < 3:
            maximum = 65536
        os.closerange(3, maximum)
        # Pidfiles gate the leader's exit, and the exit starts teardown:
        # they must land only once each descendant is fully started
        # (handler installed, group moved, lease closed). A pidfile before
        # closerange lets teardown observe an open lease and SIGKILL the
        # group without TERM (loaded-host flake).
        with open(child_pid, "w", encoding="utf-8") as output:
            output.write(str(os.getpid()))
        # Leak guard only; the TERM marker is the evidence (see the
        # single-group variant above).
        time.sleep(30)
        with open(child_term, "a", encoding="utf-8") as output:
            output.write("SELF-EXIT\n")
        os._exit(0)
    os.setpgid(0, 0)
    def stop_parent(_signum, _frame):
        with open(parent_term, "a", encoding="utf-8") as output:
            output.write("TERM\n")
        os._exit(0)
    signal.signal(signal.SIGTERM, stop_parent)
    maximum = os.sysconf("SC_OPEN_MAX")
    if not isinstance(maximum, int) or maximum < 3:
        maximum = 65536
    os.closerange(3, maximum)
    with open(parent_pid, "w", encoding="utf-8") as output:
        output.write(str(os.getpid()))
    time.sleep(30)
    with open(parent_term, "a", encoding="utf-8") as output:
        output.write("SELF-EXIT\n")
    os._exit(0)
while not (os.path.exists(parent_pid) and os.path.exists(child_pid)):
    time.sleep(0.005)
os._exit(0)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .args(["-I", "-S", "-c", program])
            .arg(&parent_pid)
            .arg(&child_pid)
            .arg(&parent_term)
            .arg(&child_term)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let end = supervise_session(command, None, |_| Ok(())).unwrap();
        let pids = [&parent_pid, &child_pid].map(|path| {
            std::fs::read_to_string(path)
                .unwrap()
                .trim()
                .parse::<u32>()
                .unwrap()
        });
        let survivors = live_fixture_processes(&pids);
        let survived_return = !survivors.is_empty();
        stop_leaked_fixture(&survivors);

        // Marker files, not elapsed time, prove TERM delivery (see the
        // single-group variant above).
        assert!(
            matches!(end, SessionEnd::Exited(status) if status.success()),
            "unexpected split-group completion: {end:?}"
        );
        assert!(
            !survived_return,
            "split-group descendants survived completion"
        );
        assert_eq!(
            std::fs::read_to_string(parent_term).ok().as_deref(),
            Some("TERM\n"),
            "moved direct child was not stopped with TERM"
        );
        assert_eq!(
            std::fs::read_to_string(child_term).ok().as_deref(),
            Some("TERM\n"),
            "same-group grandchild was not stopped with TERM"
        );
    }

    /// Returns the fixture processes still live, with the identity (PID plus
    /// kernel start tick) observed now, so a later kill can be pinned to it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn live_fixture_processes(pids: &[u32]) -> Vec<ProcessInfo> {
        pids.iter()
            .filter_map(|pid| linux_process_info(*pid))
            .filter(|process| process.live)
            .collect()
    }

    /// Kill and reap fixture descendants that a failed teardown left
    /// running, so a 30-second leak guard cannot outlive the failing test.
    /// Like `reap_fixture_daemon`, every signal and wait is gated on the
    /// identity observed in `live_fixture_processes`, so the PID cannot be
    /// recycled between that observation and the kill. That observation is
    /// taken after supervision returns, so it pins whatever then holds the
    /// fixture's PID; a reuse before it is not excluded, which is accepted
    /// on this already-failing path.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn stop_leaked_fixture(survivors: &[ProcessInfo]) {
        let ours = |survivor: &ProcessInfo| {
            linux_process_info(survivor.pid).filter(|now| now.identity == survivor.identity)
        };
        for survivor in survivors {
            if ours(survivor).is_some_and(|process| process.live) {
                // SAFETY: kill takes a PID and a signal number, no pointers;
                // the identity check above pins the PID to our fixture.
                unsafe { libc::kill(survivor.pid as libc::pid_t, libc::SIGKILL) };
            }
        }
        poll_until(Instant::now() + Duration::from_secs(5), || {
            Ok((!survivors
                .iter()
                .any(|survivor| ours(survivor).is_some_and(|process| process.live)))
            .then_some(()))
        })
        .expect("leaked fixture descendants outlived SIGKILL");
        for survivor in survivors {
            if ours(survivor).is_some() {
                // Our fixture, now a zombie adopted by this subreaper: reap
                // it. WNOHANG never blocks, and the identity match proves no
                // foreign status is collected.
                let mut status = 0;
                // SAFETY: WNOHANG never blocks; the PID is identity-verified.
                unsafe { libc::waitpid(survivor.pid as libc::pid_t, &mut status, libc::WNOHANG) };
            }
        }
    }

    #[test]
    fn session_snapshot_without_its_retained_leader_is_incomplete() {
        let mut session = Session::new(123);

        assert!(!session.observe(&[]));
    }

    #[test]
    fn snapshot_wave_consumes_one_absolute_deadline() {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(250);
        for _ in 0..3 {
            let mut command = Command::new("sleep");
            command.arg("30");
            assert!(snapshot(command, deadline).is_none());
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "each snapshot renewed the cancellation budget"
        );
    }

    #[test]
    fn final_wait_poll_stops_at_its_absolute_deadline() {
        let started = Instant::now();
        let result = poll_until(started + Duration::from_millis(40), || {
            Ok::<_, std::io::Error>(None::<()>)
        });

        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "a final observation renewed or ignored its deadline"
        );
    }

    #[test]
    fn snapshot_collects_successful_process_output() {
        let mut command = Command::new(dot_test_support::bash());
        command.args(["-c", "printf 'snapshot\\n'"]);
        assert_eq!(
            snapshot(command, Instant::now() + Duration::from_secs(1)),
            Some(b"snapshot\n".to_vec())
        );
    }

    #[test]
    fn portable_snapshot_rejects_every_malformed_nonblank_row() {
        assert_eq!(
            parse_ps_snapshot(b"\n123 1 122 121 S\n124 1 122 121 Z\n"),
            Some(vec![
                ProcessInfo {
                    pid: 123,
                    parent: 1,
                    group: 122,
                    session: 121,
                    live: true,
                    identity: ProcessIdentity {
                        pid: 123,
                        start: None,
                    },
                },
                ProcessInfo {
                    pid: 124,
                    parent: 1,
                    group: 122,
                    session: 121,
                    live: false,
                    identity: ProcessIdentity {
                        pid: 124,
                        start: None,
                    },
                },
            ])
        );
        assert_eq!(parse_ps_snapshot(b"123 S\n"), None);
        assert_eq!(parse_ps_snapshot(b"123 1 123 123 Z\nmalformed\n"), None);
        assert_eq!(parse_ps_snapshot(b"123 1 123 123 S extra\n"), None);
        // Only the full `0 -1 -1` placeholder is exited churn; a lone -1 is
        // a corrupt live row and still fails the snapshot.
        assert_eq!(parse_ps_snapshot(b"789 1 -1 -1 Z\n"), None);
        assert_eq!(parse_ps_snapshot(b"789 0 -1 5 S\n"), None);
    }

    #[test]
    fn portable_snapshot_skips_fully_dead_rows() {
        // A fully-dead (`X`) row is exited churn: its ppid/pgrp/session
        // read back as -1, which never parses as live topology. A row
        // reaped mid-read keeps its last state beside `0 -1 -1`. Both must
        // skip like a blank line instead of failing the snapshot.
        assert_eq!(
            parse_ps_snapshot(b"123 1 122 121 S\n456 -1 -1 -1 X\n789 0 -1 -1 Z\n"),
            Some(vec![ProcessInfo {
                pid: 123,
                parent: 1,
                group: 122,
                session: 121,
                live: true,
                identity: ProcessIdentity {
                    pid: 123,
                    start: None,
                },
            }])
        );
    }

    #[test]
    fn macos_membership_reads_live_session_identity() {
        let pid = std::process::id();
        let (group, session) = macos_row_membership(pid, false)
            .expect("live lookup")
            .expect("live present");
        assert!(group > 0, "live group must be resolved, got {group}");
        assert!(session > 0, "live session must be resolved, got {session}");
    }

    #[test]
    fn macos_membership_keeps_zombie_rows_without_session_identity() {
        // A reaped child is the portable stand-in for ESRCH lookups:
        // Darwin answers ESRCH for getpgid/getsid on zombies too, and
        // dropping those rows starves the leader-observed proof on macOS.
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = child.id();
        child.wait().expect("reap true");
        assert_eq!(
            macos_row_membership(pid, true).expect("zombie lookup"),
            Some((pid, pid)),
            "zombie rows keep a self-referential pair"
        );
        assert_eq!(
            macos_row_membership(pid, false).expect("gone lookup"),
            None,
            "vanished non-zombie rows stay unrelated churn"
        );
    }

    #[test]
    fn supervisor_reaps_the_session_when_a_tick_fails() {
        let scope = dot_test_support::TempDir::new("supervisor-tick-error").unwrap();
        let ready = scope.path().join("ready");
        // The leader ignores TERM, so it gives up on its own after 6000
        // polls 50ms apart: at least 300s, five times the 60s the
        // supervisor gets below, so waiting it out still fails.
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "trap '' TERM; printf '%s\\n' \"$$\" >\"$1\"; for _ in {1..6000}; do sleep 0.05; done",
                "supervisor-tick-error",
            ])
            .arg(&ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut failed_ticks = 0;
        let started = Instant::now();
        let result = supervise_session(command, None, |_| {
            if ready.exists() {
                failed_ticks += 1;
                Err(std::io::Error::other("injected tick failure"))
            } else {
                Ok(())
            }
        });
        let elapsed = started.elapsed();
        let pid = std::fs::read_to_string(&ready)
            .expect("supervisor child pid")
            .trim()
            .parse::<i32>()
            .expect("numeric supervisor child pid");

        assert_eq!(result.unwrap_err().to_string(), "injected tick failure");
        assert!(
            failed_ticks >= 2,
            "session teardown stopped draining after the first output error"
        );
        // SAFETY: a positive PID and signal zero only test existence.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        // Teardown takes at most about 40s even with late walks (1s TERM
        // grace, about 1.5s hard phase, then up to three late walks, each
        // starting within the 5s budget, and the 10s dying grace plus at most
        // two such walks), so 60s leaves room for a loaded host while waiting
        // out the 300s fixture still fails.
        assert!(
            elapsed < Duration::from_secs(60),
            "supervisor took {elapsed:?} to reap the TERM-ignoring leader"
        );
    }

    #[test]
    fn cooperative_supervisor_allows_child_cleanup_when_a_tick_fails() {
        let scope = dot_test_support::TempDir::new("cooperative-tick-error").unwrap();
        let descendant = scope.path().join("descendant.pid");
        let ready = scope.path().join("ready");
        let cleaned = scope.path().join("cleaned");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "(trap '' TERM; exec sleep 4) & child=$!; printf '%s\\n' \"$child\" >\"$1\"; trap 'kill -KILL \"$child\" 2>/dev/null; wait \"$child\" 2>/dev/null; : >\"$3\"; exit 0' TERM; printf ready >\"$2\"; wait \"$child\"",
                "cooperative-tick-error",
            ])
            .arg(&descendant)
            .arg(&ready)
            .arg(&cleaned)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut failed_ticks = 0;
        let result = supervise_child(command, None, |_| {
            if std::fs::metadata(&ready).is_ok_and(|metadata| metadata.len() > 0) {
                failed_ticks += 1;
                Err(std::io::Error::other("injected output failure"))
            } else {
                Ok(())
            }
        });
        let pid = std::fs::read_to_string(&descendant)
            .expect("cooperative descendant pid")
            .trim()
            .parse::<i32>()
            .expect("numeric cooperative descendant pid");
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survived = alive(pid);

        assert_eq!(result.unwrap_err().to_string(), "injected output failure");
        assert!(
            failed_ticks >= 2,
            "teardown stopped draining after the first output error"
        );
        assert!(cleaned.exists(), "cooperative TERM cleanup did not run");
        assert!(!survived, "tick failure leaked a provider descendant");
    }

    #[test]
    fn stopped_cooperative_child_runs_term_cleanup_before_escalation() {
        let scope = dot_test_support::TempDir::new("stopped-cooperative-child").unwrap();
        let ready = scope.path().join("ready");
        let cleaned = scope.path().join("cleaned");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "(trap '' TERM; sleep 4) & worker=$!; trap 'kill -KILL \"$worker\" 2>/dev/null; : >\"$2\"; exit 0' TERM; : >\"$1\"; kill -STOP \"$$\"; wait \"$worker\"",
                "stopped-cooperative-child",
            ])
            .arg(&ready)
            .arg(&cleaned)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let spawned = command.spawn().unwrap();
        let pid = spawned.id();
        let mut child = OwnedChild::new(spawned);
        poll_until(Instant::now() + Duration::from_secs(2), || {
            Ok(ready.exists().then_some(()))
        })
        .expect("stopped provider fixture became ready");
        // READY precedes the fixture's self-STOP: stopping here would race
        // it, and a CONT consumed before the STOP lands leaves the child
        // stopped with TERM pending until escalation KILLs it. Wait for the
        // stopped state itself so the stop below always resumes a child
        // that is provably stopped.
        poll_until(Instant::now() + Duration::from_secs(2), || {
            let mut status = 0;
            // SAFETY: direct child pid; WUNTRACED|WNOHANG reports a stop
            // without reaping. The fixture is not expected to exit before
            // the stop below, but if it does the poll fails fast here
            // instead of hanging, before any other wait can observe it.
            let waited =
                unsafe { libc::waitpid(pid as i32, &mut status, libc::WUNTRACED | libc::WNOHANG) };
            if waited < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(None);
                }
                return Err(error);
            }
            if waited == 0 {
                return Ok(None);
            }
            if libc::WIFSTOPPED(status) {
                return Ok(Some(()));
            }
            Err(std::io::Error::other(
                "stopped provider fixture exited before stopping itself",
            ))
        })
        .expect("stopped provider fixture stopped itself");

        let status = child.stop_with_tick(libc::SIGTERM, &mut || Ok(())).unwrap();

        assert!(
            status.success(),
            "provider TERM handler did not exit cleanly"
        );
        assert!(
            cleaned.exists(),
            "stopped provider never ran its TERM handler"
        );
    }

    /// Build a benign-daemon fixture: the leader records its PID,
    /// spawns a lease-inheriting daemon (double-fork equivalent via
    /// backgrounding, no closefrom — the ssh-mux-master shape), and
    /// exits with `exit_code` immediately. The daemon self-bounds
    /// with `sleep 8` so a supervision hang can never outlive the
    /// test by more than seconds.
    fn daemonizing_fixture(pidfile: &Path, daemon_pidfile: &Path, exit_code: i32) -> Command {
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "printf '%s\\n' \"$$\" >\"$1\"; bash -c 'printf \"%s\\n\" \"$$\" >\"$1\"; exec sleep 8' daemon \"$2\" & exit \"$3\"",
                "benign-daemon",
            ])
            .arg(pidfile)
            .arg(daemon_pidfile)
            .arg(exit_code.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn read_pidfile(pidfile: &Path) -> i32 {
        poll_until(Instant::now() + Duration::from_secs(5), || {
            Ok(std::fs::read_to_string(pidfile)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok().filter(|pid| *pid > 0)))
        })
        .expect("fixture pidfile")
    }

    /// SIGKILL a fixture daemon and wait until it is gone (bounded).
    /// Orphaned daemons reparent to the subreaper test process on
    /// Linux, so a bare kill-zero poll would observe the adopted
    /// zombie forever: the Linux path reaps it with an
    /// identity-validated `waitpid` (a recycled PID is never
    /// touched). Other platforms reparent to init, which reaps.
    fn reap_fixture_daemon(daemon_pidfile: &Path) {
        let pid = read_pidfile(daemon_pidfile);
        // SAFETY: the pidfile names the test's own daemon.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let identity = linux_process_info(pid as u32).map(|process| process.identity);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match linux_process_info(pid as u32) {
                    Some(process) if Some(process.identity.clone()) == identity && process.live => {
                        assert!(
                            Instant::now() < deadline,
                            "daemonizing fixture leaked its daemon"
                        );
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Some(process) if Some(process.identity.clone()) == identity => {
                        // Our daemon, now a zombie: collect it. The
                        // identity match proves this PID is still
                        // ours, so no foreign status is stolen.
                        let mut status = 0;
                        // SAFETY: WNOHANG never blocks; the PID names
                        // our identity-verified adopted child.
                        unsafe {
                            libc::waitpid(pid, &mut status, libc::WNOHANG);
                        }
                        break;
                    }
                    // Gone, or recycled by a foreign process (our
                    // daemon is dead either way; never touch it).
                    _ => break,
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let deadline = Instant::now() + Duration::from_secs(5);
            while alive(pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(!alive(pid), "daemonizing fixture leaked its daemon");
        }
    }

    /// Drain `master` until `stop` is set or the slave side goes away
    /// (read returning 0 on Linux, EIO on macOS/BSD). Runs on its own
    /// thread so the helper can never block writing while the driver
    /// waits for exit; the driver joins this thread before touching
    /// the master itself.
    fn pump_pty_master(
        master: std::os::fd::OwnedFd,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::os::fd::AsRawFd as _;
        let fd = master.as_raw_fd();
        // SAFETY: F_GETFL/F_SETFL on our own dup; nonblocking reads keep
        // the pump responsive to `stop`.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        let mut chunk = [0u8; 4096];
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            // SAFETY: `chunk` is a live writable buffer.
            let read =
                unsafe { libc::read(fd, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
            if read > 0 {
                continue;
            } else if read == 0 {
                break;
            } else {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EIO) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    /// Signal the pump thread to stop and join it. The pump's reads are
    /// nonblocking, so the join is prompt; the driver owns the master
    /// again afterward.
    fn stop_pty_pump(
        stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: std::thread::JoinHandle<()>,
    ) {
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = thread.join();
    }

    #[test]
    fn foreground_prompt_keeps_the_tty_and_resumes_for_cleanup() {
        use std::os::fd::FromRawFd as _;
        use std::os::unix::process::CommandExt as _;
        const HELPER: &str = "DOT_SUDO_PTY_HELPER";
        if std::env::var_os(HELPER).is_some() {
            let signals = Signals::install().unwrap();
            let mut sudo = std::process::Command::new("sudo");
            sudo.arg("true")
                .stdin(std::process::Stdio::inherit())
                .stdout(std::process::Stdio::inherit())
                .stderr(std::process::Stdio::inherit());
            let accepted = run_foreground_status(sudo) == 0;
            let status = signals.finish(i32::from(!accepted));
            assert_eq!(status, 128 + libc::SIGTERM);
            assert!(
                std::path::Path::new(&std::env::var_os("DOT_TEST_SUDO_CLEANED").unwrap()).exists(),
                "stopped interactive sudo did not resume to run its TERM handler"
            );
            return;
        }

        let scope = dot_test_support::TempDir::new("sudo-foreground-pty").unwrap();
        let bin = scope.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let ready = scope.path().join("sudo.ready");
        let cleaned = scope.path().join("sudo.cleaned");
        let sudo = bin.join("sudo");
        dot_test_support::publish_fixture_script(
            &sudo,
            "/usr/bin/python3 -c 'import os,sys; sys.exit(0 if all(os.isatty(fd) and os.tcgetpgrp(fd) == os.getpgrp() for fd in (0,1,2)) else 9)' || exit $?\ntrap ': >\"$DOT_TEST_SUDO_CLEANED\"; exit 0' TERM\n: >\"$DOT_TEST_SUDO_READY\"\nkill -STOP $$\nwhile :; do :; done\n",
        )
        .unwrap();

        let mut master = -1;
        let mut slave = -1;
        // SAFETY: openpty initializes both descriptors; null name/termios/
        // winsize pointers request defaults.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    // macOS takes *mut termios/*mut winsize while Linux takes
                    // *const; null_mut() satisfies both through coercion.
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        // SAFETY: successful openpty returned uniquely owned descriptors.
        let master = unsafe { std::os::fd::OwnedFd::from_raw_fd(master) };
        let slave = unsafe { std::fs::File::from_raw_fd(slave) };
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "cleanup::tests::foreground_prompt_keeps_the_tty_and_resumes_for_cleanup",
                "--nocapture",
            ])
            .env(HELPER, "1")
            .env("PATH", &bin)
            .env("DOT_TEST_SUDO_READY", &ready)
            .env("DOT_TEST_SUDO_CLEANED", &cleaned)
            .stdin(std::process::Stdio::from(slave.try_clone().unwrap()))
            .stdout(std::process::Stdio::from(slave.try_clone().unwrap()))
            .stderr(std::process::Stdio::from(slave));
        // SAFETY: the child is single-threaded after fork. These calls create
        // a fresh session, acquire fd 0's PTY as controlling terminal, and
        // place the child in its foreground process group before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0
                    // ioctl request is c_ulong on Linux/macOS but c_int on Android;
                    // the inferred cast matches each platform's declaration.
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0
                    || libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpgrp()) < 0
                {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = command.spawn().unwrap();
        // Pump the PTY master continuously from spawn: the helper must
        // never block writing while the driver waits for exit without
        // reading (classic PTY producer/consumer deadlock, and the prime
        // suspect for the macOS stop-phase stall). The pump owns a dup of
        // the master; the driver only touches the master again after the
        // pump has stopped and joined.
        let pump_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut pump_thread = Some({
            let pump_stop = std::sync::Arc::clone(&pump_stop);
            // SAFETY: openpty gave us a uniquely owned master; the dup
            // shares its description, which is exactly what a second
            // reader needs.
            let pump_master = master.try_clone().unwrap();
            std::thread::spawn(move || pump_pty_master(pump_master, pump_stop))
        });
        let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !ready.exists() && std::time::Instant::now() < ready_deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !ready.exists() {
            stop_pty_pump(&pump_stop, pump_thread.take().unwrap());
        }
        assert!(
            ready.exists(),
            "interactive sudo did not observe its foreground PTY"
        );
        // SAFETY: the fixture owns the test subprocess and its signal handler.
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        // macOS teardown is slow (process queries spawn `ps` per poll
        // versus free /proc reads on Linux): the helper deterministically
        // needs ~5s to exit after SIGTERM, so a 4s deadline fails a
        // healthy shutdown. 15s keeps 3x headroom.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                stop_pty_pump(&pump_stop, pump_thread.take().unwrap());
                break status;
            }
            if std::time::Instant::now() >= deadline {
                stop_pty_pump(&pump_stop, pump_thread.take().unwrap());
                panic!("PTY helper did not stop");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(status.success(), "PTY helper failed with {status:?}");
        assert!(
            cleaned.exists(),
            "interactive sudo cleanup marker is absent"
        );
    }

    #[test]
    fn foreground_passthrough_trusts_leader_with_lease_holding_daemon() {
        // Fresh-review-A P2-2 RED pin: a successful foreground leader
        // whose benign daemon (ssh-mux-master shape) holds the lease
        // past the deadline reports the LEADER status, not 125 —
        // shell parity for cooperative foreground children. A failed
        // leader is trusted the same way.
        for exit_code in [0, 3] {
            let scope = dot_test_support::TempDir::new("foreground-benign-daemon").unwrap();
            let pidfile = scope.path().join("leader.pid");
            let daemon_pidfile = scope.path().join("daemon.pid");
            let command = daemonizing_fixture(&pidfile, &daemon_pidfile, exit_code);
            let status = run_foreground_status(command);
            // The lease-hold premise: the daemon must still be alive
            // (proving the lease was open past the deadline).
            let daemon = read_pidfile(&daemon_pidfile);
            assert!(
                alive(daemon),
                "daemon exited before the supervision window closed"
            );
            assert_eq!(status, exit_code);
            reap_fixture_daemon(&daemon_pidfile);
        }
    }

    #[test]
    fn foreground_strict_provider_contract_keeps_125_on_open_lease() {
        // Fresh-review-A P2-2 companion pin: the PROVIDER foreground
        // path (`supervise_child`, explicit ownership contract) stays
        // strict — an open lease past leader exit is CleanupIncomplete
        // (125), never the leader status.
        let scope = dot_test_support::TempDir::new("foreground-strict-lease").unwrap();
        let pidfile = scope.path().join("leader.pid");
        let daemon_pidfile = scope.path().join("daemon.pid");
        let command = daemonizing_fixture(&pidfile, &daemon_pidfile, 0);
        let end = supervise_child(command, None, |_| Ok(())).unwrap();
        let daemon = read_pidfile(&daemon_pidfile);
        assert!(
            alive(daemon),
            "daemon exited before the supervision window closed"
        );
        assert!(
            matches!(end, SessionEnd::CleanupIncomplete),
            "provider path must stay strict on an open lease, got {end:?}"
        );
        reap_fixture_daemon(&daemon_pidfile);
    }

    /// An unconnected stream produces a real read error without closing or
    /// reusing another owner's descriptor, unlike an injected EBADF.
    fn unreadable_foreground_lease() -> SessionLease {
        use std::os::fd::FromRawFd as _;
        let mut lease = SessionLease::install(&mut Command::new("unused")).unwrap();
        // SAFETY: socket returns one new, uniquely owned descriptor.
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0);
        lease.reader = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
        lease.reader.set_nonblocking(true).unwrap();
        lease
    }

    #[test]
    fn foreground_post_exit_forwarding_never_reenters_a_failed_sink() {
        struct PartialFailure {
            calls: usize,
            bytes: Vec<u8>,
            release: PathBuf,
        }
        impl std::io::Write for PartialFailure {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.calls += 1;
                match self.calls {
                    1 => {
                        let count = bytes.len().min(7);
                        self.bytes.extend_from_slice(&bytes[..count]);
                        Ok(count)
                    }
                    2 => {
                        std::fs::write(&self.release, b"failed\n")?;
                        Err(std::io::Error::other("injected partial sink failure"))
                    }
                    _ => {
                        self.bytes.extend_from_slice(bytes);
                        Ok(bytes.len())
                    }
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let scope = dot_test_support::TempDir::new("foreground-post-exit-sink-error").unwrap();
        let finished = scope.path().join("writer-finished");
        let progress = scope.path().join("writer-progress.json");
        let terminal = scope.path().join("writer-terminal");
        let release = scope.path().join("writer-release");
        let mut command = Command::new("/usr/bin/python3");
        command
            .args([
                "-c",
                r#"import json, os, select, socket, sys, time
from pathlib import Path
started = time.monotonic()
progress = Path(sys.argv[2])
def report(phase, offset=0, error=None, terminal=False):
    state = dict(phase=phase, offset=offset, elapsed=time.monotonic()-started,
                 pid=os.getpid(), error=repr(error), errno=getattr(error, 'errno', None))
    temporary = progress.with_suffix('.tmp')
    temporary.write_text(json.dumps(state))
    temporary.replace(progress)
    if terminal:
        Path(sys.argv[3]).write_text('terminal\n')
leader = os.getpid()
if os.fork():
    os._exit(0)
deadline = time.monotonic() + 5
report('waiting_for_reap')
while True:
    try:
        os.kill(leader, 0)
    except ProcessLookupError:
        break
    if time.monotonic() >= deadline:
        report('reap_timeout', terminal=True)
        os._exit(20)
    time.sleep(0.001)
os.set_blocking(1, False)
# Keep the owner alive: destroying this socket would close stdout. A small
# actual socket capacity exercises backpressure without a throughput gate.
stdout_socket = socket.socket(fileno=1)
stdout_socket.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
capacity = stdout_socket.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF)
payload = b'x' * (64 * 1024)
assert len(payload) > capacity, (len(payload), capacity)
offset = 0
report('writing')
try:
    while offset < len(payload):
        if time.monotonic() >= deadline:
            report('write_timeout', offset, terminal=True)
            os._exit(21)
        try:
            # Stop halfway until the sink has actually failed. This forces a
            # second post-exit tick even if one drain could read all 64KiB.
            if offset == len(payload) // 2:
                while not Path(sys.argv[4]).exists():
                    if time.monotonic() >= deadline:
                        report('write_timeout', offset, terminal=True)
                        os._exit(21)
                    time.sleep(0.001)
            end = len(payload) // 2 if offset < len(payload) // 2 else len(payload)
            offset += os.write(1, payload[offset:end])
        except BlockingIOError:
            select.select([], [1], [], 0.01)
except OSError as error:
    report('write_error', offset, error, terminal=True)
    os._exit(22)
Path(sys.argv[1]).write_text('finished\n')
report('finished', offset, terminal=True)
os._exit(0)
"#,
            ])
            .arg(&finished)
            .arg(&progress)
            .arg(&terminal)
            .arg(&release)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        let mut sink = PartialFailure {
            calls: 0,
            bytes: Vec::new(),
            release,
        };
        let status = run_foreground_forward_stdout(command, &mut sink);
        // Read the child's terminal evidence before asserting. The supervisor
        // may have closed the socket immediately before a writer records its
        // error, so poll the state rather than assuming that write already ran.
        let evidence = poll_until(Instant::now() + Duration::from_secs(6), || {
            Ok(terminal
                .exists()
                .then(|| std::fs::read_to_string(&progress)))
        });
        let diagnostic = format!(
            "status={status}, sink_calls={}, sink_bytes={}, writer={evidence:?}, latest={:?}",
            sink.calls,
            sink.bytes.len(),
            std::fs::read_to_string(&progress),
        );
        assert!(
            finished.exists(),
            "finite post-exit writer did not finish: {diagnostic}"
        );
        assert_eq!(
            status, 127,
            "sink failure must reject successful leader status"
        );
        assert_eq!(
            sink.calls, 2,
            "failed sink was re-entered during lease draining"
        );
        assert_eq!(
            sink.bytes, b"xxxxxxx",
            "partially delivered bytes were replayed"
        );
    }

    /// Longer than macOS keeps the output of a terminal that nobody holds open.
    const LATE_READ: Duration = Duration::from_millis(1500);

    #[test]
    fn forward_terminal_keeps_the_output_of_a_finished_child_for_a_late_reader() {
        let (mut reader, child_end) = forward_terminal().unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "printf 'last line'"])
            .stdin(Stdio::null())
            .stdout(child_end);
        let mut child = command.spawn().unwrap();
        // The command holds a copy of the child's end until it is dropped.
        drop(command);
        assert!(child.wait().unwrap().success());
        std::thread::sleep(LATE_READ);
        let mut output = Vec::new();
        reader
            .drain(&mut output, COMMAND_CAPTURE_FINAL_BYTES)
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output), "last line");
        // Only macOS loses output, but every platform shows whether our copy is
        // still open: without one, the empty terminal reports its end.
        let ForwardReader::Terminal { master, .. } = &mut reader else {
            panic!("not a terminal");
        };
        let empty = std::io::Read::read(master, &mut [0; 1]).unwrap_err();
        assert_eq!(empty.kind(), std::io::ErrorKind::WouldBlock, "{empty}");
    }

    #[test]
    fn forward_terminal_delivers_the_last_line_past_a_stalled_sink() {
        /// Holds up the supervisor once, like a terminal that is slow to scroll.
        struct Stalled(Vec<u8>);
        impl std::io::Write for Stalled {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.0.is_empty() {
                    std::thread::sleep(LATE_READ);
                }
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "printf 'first,' >&2; sleep 0.2; printf 'last' >&2"])
            .stdin(Stdio::null());
        let mut sink = Stalled(Vec::new());
        let status = run_foreground_forward_stderr_terminal(command, &mut sink, Limit::Never);
        assert_eq!(status, 0);
        assert_eq!(String::from_utf8_lossy(&sink.0), "first,last");
    }

    #[test]
    fn forward_terminal_does_not_wait_for_a_process_that_keeps_it_open() {
        let scope = dot_test_support::TempDir::new("forward-terminal-holder").unwrap();
        let holder = scope.path().join("holder.pid");
        let mut command = Command::new("/bin/sh");
        // Like a connection that OpenSSH leaves in the background: stderr stays
        // open in a process that outlives the command.
        command
            .args([
                "-c",
                "sleep 60 </dev/null >/dev/null & echo $! >\"$1\"; printf 'done' >&2",
                "sh",
            ])
            .arg(&holder)
            .stdin(Stdio::null());
        let mut sink = Vec::new();
        let started = Instant::now();
        let status = run_foreground_forward_stderr_terminal(command, &mut sink, Limit::Never);
        let elapsed = started.elapsed();
        let pid = read_pidfile(&holder);
        // An adopted zombie would still answer a signal.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let alive = linux_process_info(pid as u32).is_some_and(|process| process.live);
        // SAFETY: signal 0 only asks whether the process exists.
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        // End the fixture before anything can fail.
        reap_fixture_daemon(&holder);
        assert!(alive, "the process that keeps the terminal open is gone");
        assert_eq!(status, 0);
        assert_eq!(String::from_utf8_lossy(&sink), "done");
        assert!(elapsed < Duration::from_secs(30), "waited for {elapsed:?}");
    }

    #[test]
    fn foreground_lease_read_failure_preserves_cause() {
        let mut lease = unreadable_foreground_lease();
        let expected = lease.closed().unwrap_err();
        let mut command = Command::new("sh");
        command.args(["-c", "exit 0"]);
        let mut child = OwnedChild::new(command.spawn().unwrap());
        child.lease = Some(lease);
        let error = child.prove_lease_closed(&mut |_| Ok(())).unwrap_err();
        assert_eq!(error.kind(), expected.kind());
        assert!(error.to_string().contains(&expected.to_string()), "{error}");
        assert!(!error.to_string().contains("descendants retained"));
    }

    #[test]
    fn foreground_trust_does_not_hide_post_exit_delivery_failure_with_open_lease() {
        let scope = dot_test_support::TempDir::new("foreground-trust-output-error").unwrap();
        let leader = scope.path().join("leader.pid");
        let daemon = scope.path().join("daemon.pid");
        let command = daemonizing_fixture(&leader, &daemon, 0);
        let mut failed_once = false;
        let result = supervise_child_with_policy(
            command,
            Limit::Never,
            |post_exit| {
                if post_exit && !failed_once {
                    failed_once = true;
                    Err(std::io::Error::other("injected post-exit delivery failure"))
                } else {
                    Ok(())
                }
            },
            ForegroundLeasePolicy::TrustLeader,
        );
        // Keep fixture cleanup before assertions: the trusted leader intentionally
        // leaves a holder behind, and failure must never leak that test process.
        reap_fixture_daemon(&daemon);
        assert!(failed_once, "post-exit capture failure was not exercised");
        assert_eq!(
            result.unwrap_err().to_string(),
            "injected post-exit delivery failure",
            "trusted leader success must not mask the capture failure"
        );
    }

    #[test]
    fn foreground_reaped_recheck_preserves_read_failure() {
        let mut lease = unreadable_foreground_lease();
        let expected = lease.closed().unwrap_err();
        let mut command = Command::new("sh");
        command.args(["-c", "exit 0"]);
        let mut child = OwnedChild::new(command.spawn().unwrap());
        child.reaped = Some(child.child().wait().unwrap());
        child.lease = Some(lease);
        let error = child
            .stop_with_tick_outcome(libc::SIGTERM, &mut |_| Ok(()))
            .status
            .unwrap_err();
        assert_eq!(error.kind(), expected.kind());
        assert!(error.to_string().contains(&expected.to_string()), "{error}");
        assert!(!error.to_string().contains("descendants retained"));
    }

    /// LD_PRELOAD shim sources: interposed `kill(2)` logs every
    /// `(pid, signal)` to `$KILL_LOG`, then calls through. Proves
    /// the no-signal-after-reap invariant with zero syscalls.
    #[cfg(target_os = "linux")]
    const KILL_COUNTER_SHIM: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/types.h>
#include <unistd.h>
int kill(pid_t pid, int sig) {
    static int (*real_kill)(pid_t, int) = 0;
    if (!real_kill) {
        real_kill = dlsym(RTLD_NEXT, "kill");
    }
    const char *log = getenv("KILL_LOG");
    if (log) {
        char comm[64] = {0};
        FILE *selfstat = fopen("/proc/self/comm", "r");
        if (selfstat) {
            size_t n = fread(comm, 1, sizeof(comm) - 1, selfstat);
            comm[n] = 0;
            fclose(selfstat);
            char *nl = comm;
            while (*nl && *nl != '\n') {
                nl++;
            }
            *nl = 0;
        }
        FILE *file = fopen(log, "a");
        if (file) {
            fprintf(file, "%s[%d] %d %d\n", comm, (int)getpid(), (int)pid, sig);
            fclose(file);
        }
    }
    return real_kill(pid, sig);
}
"#;

    #[test]
    #[cfg(target_os = "linux")]
    fn foreground_reaped_child_receives_no_signals() {
        const HELPER: &str = "DOT_FOREGROUND_NO_SIGNAL_AFTER_REAP";
        const PIDFILE: &str = "DOT_FOREGROUND_NO_SIGNAL_PIDFILE";
        const DAEMON_PIDFILE: &str = "DOT_FOREGROUND_NO_SIGNAL_DAEMON";
        const RESULT: &str = "DOT_FOREGROUND_NO_SIGNAL_RESULT";
        if std::env::var_os(HELPER).is_some() {
            let pidfile = PathBuf::from(std::env::var_os(PIDFILE).unwrap());
            let daemon_pidfile = PathBuf::from(std::env::var_os(DAEMON_PIDFILE).unwrap());
            let result = PathBuf::from(std::env::var_os(RESULT).unwrap());
            let command = daemonizing_fixture(&pidfile, &daemon_pidfile, 0);
            let started = Instant::now();
            let end = supervise_child(command, None, |_| Ok(())).unwrap();
            let elapsed_ms = started.elapsed().as_millis();
            assert!(
                matches!(end, SessionEnd::CleanupIncomplete),
                "strict helper must observe the open lease, got {end:?}"
            );
            std::fs::write(&result, elapsed_ms.to_string()).unwrap();
            // The helper is a subreaper (every supervision adopts),
            // so the orphaned daemon is its own child: collect it
            // here so `strace -f` terminates with the helper.
            reap_fixture_daemon(&daemon_pidfile);
            return;
        }

        // Fresh-review-A P2-1 RED pin: after `try_wait` reaps the
        // leader, the PID is free through the ~1s lease poll — the
        // stop path must send NO signals and NO kill to it (any of
        // them could strike an unrelated recycled PID). Two
        // independent counters prove zero kills to the reaped
        // leader: the LD_PRELOAD shim interposes libc `kill`
        // (always available — `cc` builds this crate's build
        // script), and `strace` counts true `kill(2)` syscalls
        // including std's direct-syscall `Child::kill`, which
        // bypasses libc PLT interposition (observed: pre-fix
        // LD_PRELOAD sees 2 kills, strace sees 3). The elapsed
        // bound pins the no-grace-stall behavior (one lease poll,
        // no second poll, no grace loop).
        let scope = dot_test_support::TempDir::new("foreground-no-signal").unwrap();
        let shim_source = scope.path().join("killcount.c");
        let shim_object = scope.path().join("killcount.so");
        std::fs::write(&shim_source, KILL_COUNTER_SHIM).unwrap();
        let built = Command::new("cc")
            .args([
                "-shared",
                "-fPIC",
                "-o",
                shim_object.to_str().unwrap(),
                shim_source.to_str().unwrap(),
                "-ldl",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("cc for the kill-counter shim");
        assert!(built.success(), "kill-counter shim did not compile");
        let pidfile = scope.path().join("leader.pid");
        let daemon_pidfile = scope.path().join("daemon.pid");
        let kill_log = scope.path().join("kills.log");
        let strace_log = scope.path().join("strace.log");
        let result = scope.path().join("result");
        let helper = std::env::current_exe().unwrap();
        let helper_args = [
            "--exact".to_string(),
            "cleanup::tests::foreground_reaped_child_receives_no_signals".to_string(),
            "--nocapture".to_string(),
        ];
        let mut strace_command = Command::new("strace");
        // `-f` is required: libtest runs the test body on a worker
        // thread, which stays untraced without follow-forks. The
        // helper reaps its daemon before exiting, so tracing still
        // terminates with the helper.
        strace_command
            .args([
                "-f",
                "-e",
                "trace=kill,tkill,tgkill",
                "-o",
                strace_log.to_str().unwrap(),
            ])
            .arg(&helper)
            .args(&helper_args);
        let uses_strace = std::process::Command::new("sh")
            .args(["-c", "command -v strace"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        let mut command = if uses_strace {
            strace_command
        } else {
            eprintln!("strace missing: kill proof rests on LD_PRELOAD alone");
            Command::new(&helper)
        };
        if !uses_strace {
            command.args(&helper_args);
        }
        let output = command
            .env(HELPER, "1")
            .env(PIDFILE, &pidfile)
            .env(DAEMON_PIDFILE, &daemon_pidfile)
            .env(RESULT, &result)
            .env("LD_PRELOAD", &shim_object)
            .env("KILL_LOG", &kill_log)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "no-signal helper failed with {:?}",
            output.status
        );
        let leader = read_pidfile(&pidfile);
        // The helper reaped its daemon before exiting, so the
        // lease-hold premise pins through the daemon pidfile (the
        // daemon started) plus the elapsed lower bound below (the
        // full ~1s lease poll ran — an early lease close would
        // return in milliseconds).
        assert!(daemon_pidfile.exists(), "daemon never started");
        let elapsed_ms: u128 = std::fs::read_to_string(&result)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            elapsed_ms >= 900,
            "lease poll returned in {elapsed_ms}ms without proving an open lease"
        );
        let kills = std::fs::read_to_string(&kill_log).unwrap_or_default();
        let leader_kills: Vec<&str> = kills
            .lines()
            .filter(|line| {
                let mut fields = line.split(' ');
                let _caller = fields.next();
                fields
                    .next()
                    .is_some_and(|pid| pid.parse::<i32>().is_ok_and(|pid| pid == leader))
            })
            .collect();
        if uses_strace {
            // True-syscall proof: every `kill(2)`/`tkill`/`tgkill`
            // in the helper tree, whatever issued it.
            let trace = std::fs::read_to_string(&strace_log).unwrap_or_default();
            let syscall_kills: Vec<&str> = trace
                .lines()
                .filter(|line| {
                    line.find("kill(").is_some_and(|start| {
                        line[start + "kill(".len()..]
                            .split([',', ')'])
                            .next()
                            .is_some_and(|pid| {
                                pid.trim().parse::<i32>().is_ok_and(|pid| pid == leader)
                            })
                    })
                })
                .collect();
            assert!(
                syscall_kills.is_empty(),
                "reaped leader PID {leader} received kill syscalls after reap: {syscall_kills:?} (full trace: {trace:?})"
            );
        }
        assert!(
            leader_kills.is_empty(),
            "reaped leader PID {leader} received libc kills after reap: {leader_kills:?} (full log: {kills:?})"
        );
        assert!(
            elapsed_ms < 1900,
            "reaped-child stop stalled {elapsed_ms}ms (expected one ~1s lease poll, no grace loop)"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn supervisor_drains_output_while_stopping_descendants() {
        use std::io::Read as _;
        use std::os::fd::OwnedFd;

        let scope = dot_test_support::TempDir::new("supervisor-term-output").unwrap();
        let ready = scope.path().join("ready");
        let completed = scope.path().join("completed");
        let (mut reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                // 320KB exceeds one socket buffer (so the trap blocks until the
                // supervisor drains mid-stop) but needs a single drain round
                // trip; 512KB needs two, which a loaded host cannot always
                // fit inside the one-second TERM grace.
                "set -m; (trap 'printf \"%327680s\" x; : >\"$2\"; exit 0' TERM; printf ready >\"$1\"; while :; do sleep 0.05; done) & until [[ -s $1 ]]; do sleep 0.01; done; exit 0",
                "supervisor-term-output",
            ])
            .arg(&ready)
            .arg(&completed)
            .stdin(Stdio::null())
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .stderr(Stdio::null());
        let mut output = Vec::new();
        let result = supervise_session(command, None, |_| {
            let mut drained = 0;
            while drained < 64 * 1024 {
                let mut chunk = [0u8; 8192];
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        output.extend_from_slice(&chunk[..count]);
                        drained += count;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        })
        .unwrap();

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        assert!(
            completed.exists(),
            "TERM trap was killed while writing output"
        );
        assert!(
            output.len() >= 256 * 1024,
            "TERM output never exceeded ordinary socket capacity"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn slow_grace_walks_still_give_a_term_handler_its_grace() {
        use std::io::Read as _;
        use std::os::fd::OwnedFd;

        // After the real discovery walk delivers TERM, the next two graceful
        // walks each take 600ms, as on a loaded host with a large process
        // table. The TERM handler needs several drain rounds to flush 1.25MB
        // through a socket; a grace measured in wall time spends it walking,
        // so it got two drain rounds before the settle round and KILL, and
        // died mid-write.
        let _reset = ResetGraceSeams::begin();
        GRACE_CANNED_WALKS.with(|walks| {
            *walks.borrow_mut() = [Duration::from_millis(600); 2].into_iter().collect();
        });
        let scope = dot_test_support::TempDir::new("supervisor-slow-grace-walks").unwrap();
        let ready = scope.path().join("ready");
        let completed = scope.path().join("completed");
        let (mut reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "set -m; (trap 'printf \"%1310720s\" x; : >\"$2\"; exit 0' TERM; printf ready >\"$1\"; while :; do sleep 0.05; done) & until [[ -s $1 ]]; do sleep 0.01; done; exit 0",
                "supervisor-slow-grace-walks",
            ])
            .arg(&ready)
            .arg(&completed)
            .stdin(Stdio::null())
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .stderr(Stdio::null());
        let mut output = 0usize;
        let started = Instant::now();
        let result = supervise_session(command, None, |_| {
            let mut drained = 0;
            while drained < 64 * 1024 {
                let mut chunk = [0u8; 8192];
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        output += count;
                        drained += count;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        })
        .unwrap();
        let elapsed = started.elapsed();
        let discovery = GRACE_DISCOVERY_WALK.with(std::cell::Cell::get);
        let drain_window = GRACE_DRAIN_TIME.with(std::cell::Cell::get);

        assert!(matches!(result, SessionEnd::Exited(status) if status.success()));
        // The refund is capped at one extra grace, so the graceful phase
        // lasts at most two graces. The handler's drain window is the time
        // the loop actually spent draining it, measured rather than
        // estimated. On an extremely oversubscribed host whose real
        // discovery walk eats most of the cap it can be too short to flush
        // 1.25MB through a socket; the bounded-teardown check below still
        // applies then.
        if drain_window < Duration::from_millis(300) {
            eprintln!(
                "inconclusive: the loop drained the handler for only {drain_window:?} \
                 (discovery walk {discovery:?})"
            );
        } else {
            assert!(
                completed.exists(),
                "slow walks consumed the TERM grace: handler killed after {output} bytes \
                 (discovery walk {discovery:?}, drained for {drain_window:?})"
            );
        }
        // Bounded: one refunded grace plus the walks and KILL window, far
        // from unbounded waiting on the handler.
        assert!(
            elapsed < Duration::from_secs(15),
            "teardown with slow walks took {elapsed:?}"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn slow_discovery_walk_is_followed_by_drain_only_rounds() {
        // A slow discovery walk leaves a TERM handler as starved as a slow
        // loop walk does, so the first graceful walk must also wait out its
        // cost instead of running straight away. Only the lower bound is
        // asserted, so scheduling delay cannot fail it.
        let _reset = ResetGraceSeams::begin();
        let delay = Duration::from_millis(600);
        GRACE_DISCOVERY_DELAY.with(|slot| slot.set(Some(delay)));
        GRACE_CANNED_WALKS.with(|walks| {
            *walks.borrow_mut() = [Duration::from_millis(300); 1].into_iter().collect();
        });
        let scope = dot_test_support::TempDir::new("supervisor-slow-discovery").unwrap();
        let ready = scope.path().join("ready");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "set -m; (trap 'exit 0' TERM; printf ready >\"$1\"; while :; do sleep 0.05; done) & until [[ -s $1 ]]; do sleep 0.01; done; exit 0",
                "supervisor-slow-discovery",
            ])
            .arg(&ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let result = supervise_session(command, None, |_| Ok(())).unwrap();

        assert!(
            matches!(result, SessionEnd::Exited(status) if status.success()),
            "teardown failed: {result:?}"
        );
        let discovery = GRACE_DISCOVERY_WALK
            .with(std::cell::Cell::get)
            .expect("discovery walk ran");
        let first_walk = GRACE_WALK_STARTS
            .with(|starts| starts.borrow().first().copied())
            .expect("a graceful walk ran");
        let discovery_end = GRACE_DISCOVERY_ENDED
            .with(std::cell::Cell::get)
            .expect("discovery end recorded");
        let deadline = GRACE_DEADLINE_AFTER_DISCOVERY
            .with(std::cell::Cell::get)
            .expect("refunded deadline recorded");
        // The walk waits out the discovery walk's excess, unless the refunded
        // (capped) grace runs out first; then the guaranteed round is forced.
        // A host slow enough to exhaust the cap still checks the forced walk.
        let excess = discovery.saturating_sub(Duration::from_millis(GRACE_INTERVAL_MS));
        let earliest = (discovery_end + excess).min(deadline);
        let gap = first_walk.saturating_duration_since(discovery_end);
        assert!(
            first_walk >= earliest,
            "the first graceful walk started {gap:?} after a {discovery:?} discovery walk; \
             it must drain for {:?} first",
            earliest.saturating_duration_since(discovery_end)
        );
    }

    // Stops a session whose leader's TERM handler forks a member that traps
    // TERM itself, so the supervisor has never seen that member before the
    // stop. `discovery_delay` is added to the real discovery walk; when it
    // outlasts the grace deadline the discovery snapshot is refused, so only
    // a graceful-loop walk can find the member and deliver TERM before the
    // KILL phase. The member's trap marks `termed`, ignores further TERMs (so
    // the supervisor's TERM to its `sleep` cannot cut the trap short), sleeps
    // `trap_time`, then marks `completed`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn starved_discovery_session(discovery_delay: Duration, trap_time: &str) -> (bool, bool) {
        let scope = dot_test_support::TempDir::new("supervisor-starved-discovery").unwrap();
        let ready = scope.path().join("ready");
        let member_ready = scope.path().join("member-ready");
        let termed = scope.path().join("termed");
        let completed = scope.path().join("completed");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "trap '(trap \": >\\\"$3\\\"; trap \\\"\\\" TERM; sleep $5; : >\\\"$4\\\"; exit 0\" TERM; : >\"$2\"; while :; do sleep 0.05; done) & wait' TERM; : >\"$1\"; while :; do sleep 0.05; done",
                "supervisor-starved-discovery",
            ])
            .arg(&ready)
            .arg(&member_ready)
            .arg(&termed)
            .arg(&completed)
            .arg(trap_time)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        isolate(&mut command);
        let mut child = command.spawn().unwrap();
        let _registration = StatusChildRegistration::new(child.id());
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "fixture leader never became ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        GRACE_DISCOVERY_DELAY.with(|slot| slot.set(Some(discovery_delay)));
        let mut tick = || {
            // Hold the first tick until the handler-forked member is up, so
            // it exists before any graceful-loop walk.
            let wait = Instant::now() + Duration::from_secs(5);
            while !member_ready.exists() && Instant::now() < wait {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        };
        let _ = stop_session_with_tick(&mut child, libc::SIGTERM, &mut tick);
        let _ = child.kill();
        let _ = child.wait();
        (termed.exists(), completed.exists())
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn refused_discovery_walk_still_gives_the_member_its_grace() {
        // The discovery snapshot starts after the grace deadline and is
        // refused, so the member is unsignaled; its refunded grace still has
        // most of a second left. The loop must walk at once and deliver TERM
        // with that time left for the trap, instead of draining a handler
        // that was never signaled and reaching the member only at the end.
        let _reset = ResetGraceSeams::begin();
        let (termed, completed) =
            starved_discovery_session(grace_duration() + Duration::from_millis(100), "0.3");

        assert!(termed, "the member never received TERM");
        // The deadline is already at the cap, so the first walk's own cost is
        // not refunded: a walk that eats most of the remaining ~0.9s leaves
        // too little for the 0.3s trap on a starved host. Delivery is still
        // asserted above; only the trap's completion is skipped then.
        let first_walk = GRACE_WALK_COSTS.with(|costs| costs.borrow().first().copied());
        if first_walk.is_some_and(|cost| cost > Duration::from_millis(400)) {
            eprintln!("inconclusive: the first graceful walk took {first_walk:?}");
            return;
        }
        assert!(
            completed,
            "the member's TERM trap was killed before it could finish (first walk {first_walk:?})"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn forced_graceful_round_walks_with_a_live_deadline() {
        // Discovery outlasts even the refunded grace, so the loop starts
        // with the deadline already gone. The guaranteed round must still
        // walk, and with a deadline a snapshot will start under; a walk on
        // the expired deadline is refused and observes nothing.
        let _reset = ResetGraceSeams::begin();
        let _ = starved_discovery_session(grace_duration() * 2 + Duration::from_millis(100), "0");
        let results = GRACE_WALK_RESULTS.with(|results| results.borrow().clone());

        assert!(
            !results.is_empty(),
            "no graceful round ran after a starved discovery walk"
        );
        assert!(
            results[0].is_some(),
            "the forced graceful round was refused: {results:?}"
        );
    }

    #[test]
    fn empty_walks_never_delay_the_next_walk() {
        let later = Instant::now() + Duration::from_secs(1);
        // A walk that still saw a member keeps its drain gap.
        assert_eq!(drain_gap_end(later, 0), later);
        // After an empty walk the remaining work is proof: walk again now.
        assert!(drain_gap_end(later, 1) <= Instant::now());
        assert!(drain_gap_end(later, 2) <= Instant::now());
    }

    #[test]
    fn grace_refunds_only_slow_walks_and_never_past_its_cap() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let cap = now + Duration::from_secs(2);
        // A walk within one grace interval is ordinary polling.
        let (unchanged, next) = grace_after_walk(deadline, cap, Duration::from_millis(40));
        assert_eq!(unchanged, deadline);
        assert!(next <= Instant::now());
        // A slow walk's excess over one interval is refunded and delays the
        // next walk by the same amount.
        let (refunded, next) = grace_after_walk(deadline, cap, Duration::from_millis(450));
        assert_eq!(refunded, deadline + Duration::from_millis(400));
        assert!(next >= now + Duration::from_millis(400));
        // Refunds stop at the cap.
        let (capped, _) = grace_after_walk(refunded, cap, Duration::from_secs(5));
        assert_eq!(capped, cap);
        // A cap at the deadline (uncatchable first signal) refunds nothing
        // and never delays the next walk.
        let (fixed, next) = grace_after_walk(deadline, deadline, Duration::from_secs(1));
        assert_eq!(fixed, deadline);
        assert!(next <= Instant::now());
    }

    /// Run `script` under Bash, with the marker file that its escaped process
    /// writes its PID to, and expect a refusal that names just that process.
    #[cfg(target_os = "macos")]
    fn refuse_escaped_process(script: &str) {
        let scope = dot_test_support::TempDir::new("supervisor-unpinned-member").unwrap();
        let marker = scope.path().join("descendant");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args(["-c", script, "supervisor-unpinned-member"])
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let started = Instant::now();
        let outcome = supervise_session(command, None, |_| Ok(()));
        let elapsed = started.elapsed();
        let pid = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        let survived = alive(pid);
        // SAFETY: the fixture wrote this positive PID and sleeps for a minute.
        unsafe { libc::kill(pid, libc::SIGKILL) };

        let error = outcome.expect_err("an escaped process read as success");
        assert!(
            error
                .to_string()
                .contains("safe descendant delivery has no stable process authority")
        );
        // The refusal names the escaped helper and says the leader itself
        // succeeded, so a caller can explain the failure.
        let refusal = unpinned_survivors(&error).expect("typed refusal");
        assert_eq!(
            refusal
                .survivors
                .iter()
                .map(|survivor| survivor.pid)
                .collect::<Vec<_>>(),
            [pid as u32]
        );
        assert!(refusal.survivors[0].name.is_some());
        assert_eq!(refusal.exit.and_then(|status| status.code()), Some(0));
        assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
        assert!(survived, "the escaped process was signaled");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn supervisor_fails_closed_for_an_unpinned_escaped_member() {
        refuse_escaped_process(ESCAPED_MEMBER);
    }

    /// The helper ends during the teardown, but the daemon it started does not,
    /// and nothing ties that to the session any more.
    #[test]
    #[cfg(target_os = "macos")]
    fn supervisor_fails_closed_for_the_daemon_of_an_ended_helper() {
        refuse_escaped_process(
            r#"python3 -c 'import os, sys, time
os.setpgid(0, 0)
if os.fork():
    time.sleep(1.5)
    os._exit(0)
os.setsid()
os.closerange(3, 4096)
open(sys.argv[1], "w").write(str(os.getpid()))
time.sleep(60)' "$1" </dev/null >/dev/null 2>&1 & until [[ -s $1 ]]; do sleep 0.01; done"#,
        );
    }

    /// A tool's telemetry logger detaches into its own group and ends moments
    /// after the command did. That is no leftover.
    #[test]
    #[cfg(target_os = "macos")]
    fn an_escaped_member_that_ends_by_itself_is_no_failure() {
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "set -m; for _ in 1 2 3; do sleep 0.4 </dev/null >/dev/null 2>&1 & done; exit 3",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let started = Instant::now();
        let end = supervise_session(command, None, |_| Ok(())).expect("no refusal");
        assert!(
            matches!(&end, SessionEnd::Exited(status) if status.code() == Some(3)),
            "{end:?}"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "the members had ended before the command, so nothing was tested"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_native_snapshot_lists_current_process() {
        let snapshot = macos_native_snapshot(Instant::now() + Duration::from_secs(5))
            .expect("native snapshot succeeds");
        let me = std::process::id();
        let row = snapshot
            .iter()
            .find(|process| process.pid == me)
            .expect("current process row present");
        assert!(row.live, "current process must be live: {row:?}");
        // The native row must match the per-PID resolver the snapshot is
        // built from, so rows stay consistent across the walk.
        let resolved = macos_native_process_info(me)
            .expect("resolver succeeds")
            .expect("current process row resolves");
        assert_eq!(row.parent, resolved.parent);
        assert_eq!(row.group, resolved.group);
        assert_eq!(row.session, resolved.session);
        // The native row must also match the `ps` fallback's membership
        // query for the same PID, pinning cross-source interchangeability.
        let (group, session) = macos_row_membership(me, false)
            .expect("fallback membership succeeds")
            .expect("current process membership present");
        assert_eq!(row.group, group);
        assert_eq!(row.session, session);
        // SAFETY: getppid takes no arguments and always succeeds.
        assert_eq!(row.parent, unsafe { libc::getppid() } as u32);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_native_snapshot_lists_an_unreaped_zombie() {
        // SAFETY: fork in a threaded test is safe when the child calls
        // only async-signal-safe functions before exiting immediately.
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork the zombie fixture");
        if child == 0 {
            unsafe { libc::_exit(0) };
        }
        let zombie = child as u32;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = macos_native_snapshot(deadline).expect("snapshot succeeds");
            match snapshot.iter().find(|process| process.pid == zombie) {
                // The teardown proof requires the unreaped leader to be
                // listed as present-but-dead, like the `ps` fallback.
                Some(row) if !row.live => break,
                _ if Instant::now() >= deadline => {
                    panic!("unreaped zombie was never listed as not-live")
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        // SAFETY: the fixture child is our direct child; reap it.
        unsafe {
            libc::waitpid(child, std::ptr::null_mut(), 0);
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn reap_deadline_does_not_wait_for_a_still_running_member() {
        let started = Instant::now();
        let reaped = reap_owned(
            vec![vec![10_u32]],
            started + Duration::from_millis(50),
            |_| WaitState::Running,
        );
        assert!(started.elapsed() < Duration::from_millis(250));
        assert_eq!(reaped, [false]);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn reap_retries_not_child_after_adoption_progress() {
        let mut calls = Vec::new();
        let mut grandchild_calls = 0;
        let reaped = reap_owned(
            vec![vec![10_u32, 20]],
            Instant::now() + Duration::from_secs(1),
            |pid| {
                calls.push(*pid);
                if *pid == 10 {
                    grandchild_calls += 1;
                    if grandchild_calls == 1 {
                        WaitState::NotChild
                    } else {
                        WaitState::Reaped
                    }
                } else {
                    WaitState::Reaped
                }
            },
        );
        assert_eq!(calls, [10, 20, 10]);
        assert_eq!(reaped, [true]);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn reap_reports_an_unadopted_member_without_progress() {
        let reaped = reap_owned(
            vec![vec![10_u32]],
            Instant::now() + Duration::from_secs(1),
            |_| WaitState::NotChild,
        );

        assert_eq!(reaped, [false]);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn reap_retries_interrupted_wait() {
        let mut calls = 0;
        let reaped = reap_owned(
            vec![vec![10_u32]],
            Instant::now() + Duration::from_secs(1),
            |_| {
                calls += 1;
                if calls == 1 {
                    WaitState::Interrupted
                } else {
                    WaitState::Reaped
                }
            },
        );
        assert_eq!(calls, 2);
        assert_eq!(reaped, [true]);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn reap_pass_visits_later_sessions_when_an_earlier_member_runs() {
        let mut calls = Vec::new();
        let reaped = reap_owned(
            vec![vec![10_u32], vec![20]],
            Instant::now() + Duration::from_millis(30),
            |pid| {
                calls.push(*pid);
                if *pid == 10 {
                    WaitState::Running
                } else {
                    WaitState::Reaped
                }
            },
        );
        assert!(calls.starts_with(&[10, 20]));
        assert_eq!(reaped, [false, true]);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn reap_reports_a_stable_handle_wait_failure() {
        let reaped = reap_owned(
            vec![vec![10_u32]],
            Instant::now() + Duration::from_secs(1),
            |_| WaitState::Terminal,
        );

        assert_eq!(reaped, [false]);
    }

    #[test]
    fn session_cannot_report_success_with_a_live_observed_member() {
        let mut session = Session::new(123);
        session.current.insert(
            124,
            ProcessInfo {
                pid: 124,
                parent: 123,
                group: 123,
                session: 123,
                live: true,
                identity: ProcessIdentity {
                    pid: 124,
                    start: None,
                },
            },
        );

        session.note_survivors();

        assert_eq!(
            session.error.expect("live member must fail cleanup").kind(),
            std::io::ErrorKind::Other
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn unsupported_pidfd_fails_closed() {
        let error = stable_pidfd(PidFd::Unsupported).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    }

    #[test]
    fn authority_refusal_travels_the_deferred_error_channel() {
        let refusal = || {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "safe descendant delivery has no stable process authority",
            )
        };
        // A refusal with a clean tick surfaces as the call's error.
        let mut sessions = vec![Session::new(11), Session::new(12)];
        sessions[1].authority_error = Some(refusal());
        let error = merge_authority_errors(&mut sessions, Ok(())).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("no stable process authority"));
        // No refusal leaves the tick result untouched.
        let mut sessions = vec![Session::new(11)];
        assert!(merge_authority_errors(&mut sessions, Ok(())).is_ok());
        // An existing tick error takes precedence over a later refusal.
        let mut sessions = vec![Session::new(11)];
        sessions[0].authority_error = Some(refusal());
        let tick_error = std::io::Error::other("drain failed");
        let error = merge_authority_errors(&mut sessions, Err(tick_error)).unwrap_err();
        assert_eq!(error.to_string(), "drain failed");
    }

    fn escaped_member(pid: u32, parent: u32) -> ProcessInfo {
        ProcessInfo {
            pid,
            parent,
            group: pid,
            session: 11,
            live: true,
            identity: ProcessIdentity { pid, start: None },
        }
    }

    #[test]
    fn unpinned_refusal_names_its_survivors_and_keeps_its_message() {
        let me = std::process::id();
        // This process as a snapshot would have observed it; macOS names a
        // member only when its parent and group still match.
        // SAFETY: getppid and getpgrp take no arguments and cannot fail.
        let (parent, group) = unsafe { (libc::getppid() as u32, libc::getpgrp() as u32) };
        let members = [
            ProcessInfo {
                parent,
                group,
                ..escaped_member(me, parent)
            },
            escaped_member(u32::MAX - 3, 11),
        ];
        let error = unpinned_survivor_error(members.iter());

        // The message callers already match on is unchanged.
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(error.to_string(), UNPINNED_SURVIVOR_MESSAGE);
        let refusal = unpinned_survivors(&error).expect("typed refusal");
        assert_eq!(refusal.unnamed, 0);
        assert_eq!(refusal.exit, None);
        assert_eq!(refusal.survivors.len(), 2);
        assert_eq!(
            (refusal.survivors[0].pid, refusal.survivors[0].parent),
            (me, parent)
        );
        // The message survives `Debug` too, which teardown reporters log.
        assert!(format!("{error:?}").contains(UNPINNED_SURVIVOR_MESSAGE));
        // A PID whose parent or group no longer matches the observation may
        // have been reused, so macOS leaves it unnamed.
        #[cfg(target_os = "macos")]
        assert_eq!(process_name(&escaped_member(me, 1)), None);
        // A live process's name is read at refusal time; a PID that no
        // longer exists is still named by number alone.
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        assert!(refusal.survivors[0].name.is_some());
        assert_eq!(refusal.survivors[1].name, None);
    }

    #[test]
    fn unpinned_refusal_caps_named_survivors() {
        let members = (0..MAX_NAMED_SURVIVORS as u32 + 3)
            .map(|offset| escaped_member(u32::MAX - 100 + offset, 1))
            .collect::<Vec<_>>();
        let error = unpinned_survivor_error(members.iter());
        let refusal = unpinned_survivors(&error).expect("typed refusal");
        assert_eq!(refusal.survivors.len(), MAX_NAMED_SURVIVORS);
        assert_eq!(refusal.unnamed, 3);
    }

    #[test]
    fn untyped_errors_carry_no_survivors() {
        assert!(unpinned_survivors(&std::io::Error::other("drain failed")).is_none());
        let os = std::io::Error::from_raw_os_error(libc::EPERM);
        assert!(unpinned_survivors(&os).is_none());
    }

    #[test]
    fn deferred_refusal_reports_the_leader_exit_status() {
        use std::os::unix::process::ExitStatusExt as _;

        let refusal = unpinned_survivor_error([escaped_member(12, 1)].iter());
        let ended = decide_after_cleanup_reported(
            Ok(std::process::ExitStatus::from_raw(0)),
            &Limit::Never,
            Some(refusal),
            |_| panic!("a deferred refusal must not complete"),
            &mut |_| panic!("a refusal is not a cleanup failure"),
        );
        let error = ended.expect_err("the refusal is the call's error");
        let refusal = unpinned_survivors(&error).expect("typed refusal");
        assert_eq!(refusal.exit.and_then(|status| status.code()), Some(0));

        // Any other deferred error passes through untouched.
        let ended = decide_after_cleanup_reported(
            Ok(std::process::ExitStatus::from_raw(0)),
            &Limit::Never,
            Some(std::io::Error::other("drain failed")),
            |_| panic!("a deferred error must not complete"),
            &mut |_| panic!("a deferred error is not a cleanup failure"),
        );
        assert_eq!(ended.unwrap_err().to_string(), "drain failed");
    }

    #[test]
    fn leader_exit_never_overwrites_a_recorded_status() {
        use std::os::unix::process::ExitStatusExt as _;

        let first = std::process::ExitStatus::from_raw(3 << 8);
        let error = with_leader_exit(
            unpinned_survivor_error([escaped_member(12, 1)].iter()),
            first,
        );
        let error = with_leader_exit(error, std::process::ExitStatus::from_raw(0));
        let refusal = unpinned_survivors(&error).expect("typed refusal");
        assert_eq!(refusal.exit.and_then(|status| status.code()), Some(3));
    }

    #[test]
    fn process_names_are_neutralized_for_display() {
        assert_eq!(display_process_name(b"helper\n"), Some("helper".into()));
        assert_eq!(
            display_process_name(b"a\x1b[2Jb\tc"),
            Some("a?[2Jb?c".into())
        );
        assert_eq!(display_process_name(b"\xffname"), Some("?name".into()));
        // A right-to-left override (U+202E) could reorder the warning line.
        assert_eq!(
            display_process_name("ab\u{202e}cd".as_bytes()),
            Some("ab???cd".into())
        );
        assert_eq!(display_process_name(b"two words"), Some("two words".into()));
        assert_eq!(display_process_name(b""), None);
        assert_eq!(display_process_name(b"\n"), None);
    }

    #[test]
    fn authority_refusal_suppresses_survivor_error() {
        // A refusal means delivery was never attempted, so survivor
        // accounting must not record a second error that would suppress
        // the refusal into CleanupIncomplete.
        let mut session = Session::new(11);
        session.current.insert(
            12,
            ProcessInfo {
                pid: 12,
                parent: 11,
                group: 99,
                session: 11,
                live: true,
                identity: ProcessIdentity {
                    pid: 12,
                    start: None,
                },
            },
        );
        session.authority_error = Some(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "safe descendant delivery has no stable process authority",
        ));
        session.note_survivors();
        assert!(session.error.is_none());
        assert!(session.authority_error.is_some());
        // The refusal lasts as long as the member does, and the next walk still
        // knows the member when nothing else ties it to the session.
        let mut brief = Session::new(11);
        brief.current.insert(12, escaped_member(12, 1));
        brief.judge_unpinned();
        assert!(brief.authority_error.is_some());
        let mut stranger = escaped_member(12, 1);
        stranger.session = 12;
        assert_eq!(
            brief.escaped_identities(&[stranger, escaped_member(13, 1)]),
            [escaped_member(12, 1).identity]
        );
        brief.current.get_mut(&12).expect("member").live = false;
        brief.judge_unpinned();
        assert!(brief.authority_error.is_none());
        assert!(
            brief
                .escaped_identities(&[escaped_member(12, 1)])
                .is_empty()
        );
        // Without a refusal, live survivors still record.
        let mut plain = Session::new(11);
        plain.current.insert(
            12,
            ProcessInfo {
                pid: 12,
                parent: 11,
                group: 99,
                session: 11,
                live: true,
                identity: ProcessIdentity {
                    pid: 12,
                    start: None,
                },
            },
        );
        plain.note_survivors();
        assert!(plain.error.is_some());
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn survivor_detail_names_why_kill_did_not_finish() {
        // A setuid member that kept root as its real UID, already inside
        // do_exit (flags 0x400104 carry PF_EXITING) with a KILL queued on the
        // shared set, blocked on a filesystem wait. Comm holds `) ` so the
        // parser must split at the last one.
        let stat = b"77 (su) do) D 1 70 70 0 -1 4194564 0 0 0 0 0 0 0 0 20 0 3 0 4242 0 0";
        let status = "Name:\tsu) do\nUid:\t0\t0\t0\t0\nSigPnd:\t0000000000000000\n\
                      ShdPnd:\t0000000000000100\n";
        assert_eq!(
            format_survivor(
                77,
                Some(4242),
                stat,
                Some(status),
                Some("fuse_wait\n"),
                Some(Path::new("/tmp/suite.tmp/x (deleted)")),
            ),
            "77: state=D exiting sigkill=pending uid=0,0,0 ppid=1 pgid=70 sid=70 threads=3 \
             wchan=fuse_wait comm=su) do cwd=\"/tmp/suite.tmp/x (deleted)\"",
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn survivor_detail_degrades_without_status_or_command() {
        // A live task with no KILL queued, unreadable status, a hidden wait
        // channel, and an unreadable cwd (another UID, or released on exit).
        let stat = b"78 (sleep) S 1 70 70 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 4242 0 0";
        assert_eq!(
            format_survivor(78, None, stat, None, Some("0"), None),
            "78: state=S sigkill=? uid=? ppid=1 pgid=70 sid=70 threads=1 comm=sleep",
        );
        let status = "Uid:\t1000\t1000\t1000\t1000\nSigPnd:\t0\nShdPnd:\t0\n";
        assert!(
            format_survivor(78, None, stat, Some(status), None, None)
                .contains(" sigkill=none uid=1000,1000,1000 "),
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn survivor_detail_reports_a_recycled_pid_as_reused() {
        let stat = b"79 (sh) S 1 79 79 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 5000 0 0";
        assert_eq!(
            format_survivor(79, Some(4242), stat, None, None, None),
            "79: reused"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn survivor_error_carries_fresh_procfs_detail() {
        let scope = dot_test_support::TempDir::new("survivor-detail").unwrap();
        let cwd = std::fs::canonicalize(scope.path()).unwrap();
        let mut command = Command::new("sleep");
        command.arg("30").current_dir(&cwd).stdin(Stdio::null());
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        // Keep a concurrent test's adopted-zombie sweep from reaping the
        // killed fixture before `wait` below.
        let _registration = StatusChildRegistration::new(pid);
        // The fork runs this test binary until exec; wait for the sleep image
        // so comm is the fixture's, not ours.
        let deadline = Instant::now() + Duration::from_secs(10);
        let process = loop {
            let process = linux_process_info(pid).expect("fixture process identity");
            if survivor_detail(pid, process.identity.start).contains(" comm=sleep") {
                break process;
            }
            assert!(Instant::now() < deadline, "fixture never exec'd sleep");
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut session = Session::new(pid);
        session.current.insert(pid, process.clone());

        session.note_survivors();

        let message = session
            .error
            .expect("live member must fail cleanup")
            .to_string();
        // SAFETY: getuid takes no arguments and cannot fail.
        let uid = unsafe { libc::getuid() };
        assert!(
            message.contains(&format!("current=[{pid}] retained=[]); {pid}: state=")),
            "{message}"
        );
        assert!(message.contains(" sigkill=none "), "{message}");
        assert!(
            message.contains(&format!(" uid={uid},{uid},{uid} ")),
            "{message}"
        );
        assert!(
            message.ends_with(&format!(" comm=sleep cwd=\"{}\"", cwd.display())),
            "{message}"
        );

        child.kill().unwrap();
        child.wait().unwrap();
        // A reaped PID is gone, or already names an unrelated process.
        let after = survivor_detail(pid, process.identity.start);
        assert!(
            after == format!("{pid}: gone") || after == format!("{pid}: reused"),
            "{after}"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn member_claim_rejects_a_stale_start_generation() {
        let mut command = Command::new("sleep");
        command.arg("4").stdin(Stdio::null());
        isolate(&mut command);
        let mut child = command.spawn().unwrap();
        let current = linux_process_info(child.id()).expect("fixture process identity");
        let mut stale = current.clone();
        stale.identity.start = stale.identity.start.map(|start| start.saturating_add(1));

        assert!(OwnedMember::claim(&stale).unwrap().is_none());
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn live_same_group_member_requires_stable_reap_authority() {
        let process = ProcessInfo {
            pid: 124,
            parent: 123,
            group: 123,
            session: 123,
            live: true,
            identity: ProcessIdentity {
                pid: 124,
                start: Some(88),
            },
        };

        assert!(!member_claim_failure_is_fatal(&process, 123));
        let escaped = ProcessInfo {
            group: 124,
            session: 124,
            ..process
        };
        assert!(member_claim_failure_is_fatal(&escaped, 123));
    }

    #[test]
    fn only_an_escaped_member_requires_direct_signal_authority() {
        let anchored = ProcessInfo {
            pid: 124,
            parent: 123,
            group: 123,
            session: 123,
            live: true,
            identity: ProcessIdentity {
                pid: 124,
                start: None,
            },
        };
        let escaped = ProcessInfo {
            group: 124,
            ..anchored.clone()
        };

        assert!(!requires_direct_signal_authority(&anchored, 123));
        assert!(requires_direct_signal_authority(&escaped, 123));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_identity_includes_the_kernel_start_tick() {
        let process = parse_proc_process(
            123,
            b"123 (nested ) name) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 77\n",
        )
        .expect("valid proc stat fixture");

        assert_eq!(process.pid, 123);
        assert_eq!(process.group, 2);
        assert_eq!(process.session, 3);
        assert_eq!(process.identity.start, Some(77));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn incomplete_proc_snapshot_is_not_authoritative() {
        let root = dot_test_support::TempDir::new("incomplete-proc-snapshot").unwrap();
        let process = root.path().join("123");
        std::fs::create_dir(&process).unwrap();
        std::fs::create_dir(process.join("stat")).unwrap();

        assert!(
            proc_process_snapshot(root.path(), Instant::now() + Duration::from_secs(1)).is_none()
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_snapshot_skips_fully_dead_rows() {
        // A fully-dead (`X`) row is exited churn: the kernel reports its
        // ppid/pgrp/session as -1/0, which never parses as live topology.
        // Observed under fork storms (`2871753 (dot) X 0 -1 -1 ...`); it
        // must skip like a vanished entry instead of failing the snapshot
        // (loaded-host DOT_TEARDOWN_FAIL).
        let root = dot_test_support::TempDir::new("dead-proc-snapshot").unwrap();
        let live = root.path().join("123");
        std::fs::create_dir(&live).unwrap();
        std::fs::write(
            live.join("stat"),
            b"123 (stat) R 1 123 123 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 100 0 0",
        )
        .unwrap();
        let dead = root.path().join("456");
        std::fs::create_dir(&dead).unwrap();
        std::fs::write(
            dead.join("stat"),
            b"456 (dot) X 0 -1 -1 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0",
        )
        .unwrap();
        // A zombie reaped while its row was read keeps `Z` beside the
        // placeholder topology; it is the same churn.
        let reaped = root.path().join("789");
        std::fs::create_dir(&reaped).unwrap();
        std::fs::write(
            reaped.join("stat"),
            b"789 (sh) Z 0 -1 -1 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0",
        )
        .unwrap();
        let snapshot = proc_process_snapshot(root.path(), Instant::now() + Duration::from_secs(5));
        let snapshot = snapshot.expect("a dead row failed the whole snapshot");
        assert_eq!(
            snapshot,
            vec![ProcessInfo {
                pid: 123,
                parent: 1,
                group: 123,
                session: 123,
                live: true,
                identity: ProcessIdentity {
                    pid: 123,
                    start: Some(100),
                },
            }],
            "a dead row was not skipped"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_snapshot_honors_an_expired_deadline() {
        // The snapshot stays fail-closed under a spent budget: an expired
        // deadline must refuse the walk rather than return a partial table.
        let root = dot_test_support::TempDir::new("expired-proc-snapshot").unwrap();
        let live = root.path().join("123");
        std::fs::create_dir(&live).unwrap();
        std::fs::write(
            live.join("stat"),
            b"123 (stat) R 1 123 123 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 100 0 0",
        )
        .unwrap();
        assert!(
            proc_process_snapshot(root.path(), Instant::now() - Duration::from_secs(1)).is_none(),
            "an expired deadline still produced a snapshot"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn completion_snapshot_budget_covers_the_live_table() {
        // The completion budget exists because a full table walk costs
        // hundreds of milliseconds on a loaded host (observed to 800ms);
        // it must suffice for the real table on the test host. A loaded
        // host could still exceed it — but then the snapshot fails closed
        // (verified above) and teardown retries instead of misreading.
        assert!(
            process_snapshot(completion_snapshot_deadline()).is_some(),
            "the completion snapshot budget cannot cover the live table"
        );
    }

    /// A procfs stat row for `pid` with every numeric field zero except the
    /// topology, the start tick, and the environment bounds (fields 50-51).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn stat_with_environ_bounds(
        pid: u32,
        state: &str,
        parent: u32,
        env_start: u64,
        env_end: u64,
    ) -> String {
        stat_with_flags(pid, state, 0, parent, env_start, env_end)
    }

    /// [`stat_with_environ_bounds`] with the task flags (field 9) set.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn stat_with_flags(
        pid: u32,
        state: &str,
        flags: u64,
        parent: u32,
        env_start: u64,
        env_end: u64,
    ) -> String {
        // Post-comm fields: index 0 is field 3 (state), so field N is N - 3.
        let mut fields = vec!["0".to_string(); 50];
        fields[0] = state.to_string();
        fields[9 - 3] = flags.to_string();
        fields[1] = parent.to_string();
        fields[2] = pid.to_string();
        fields[3] = pid.to_string();
        fields[22 - 3] = "77".to_string();
        fields[50 - 3] = env_start.to_string();
        fields[51 - 3] = env_end.to_string();
        format!("{pid} (sleep) {}\n", fields.join(" "))
    }

    /// Write a fake procfs PID directory: `environ` (when given) and `stat`
    /// (when given).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn fake_proc_entry(root: &Path, pid: u32, environ: Option<&[u8]>, stat: Option<&str>) {
        let entry = root.join(pid.to_string());
        std::fs::create_dir_all(&entry).unwrap();
        if let Some(environ) = environ {
            std::fs::write(entry.join("environ"), environ).unwrap();
        }
        if let Some(stat) = stat {
            std::fs::write(entry.join("stat"), stat).unwrap();
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn empty_environ_mid_exec_is_pending_not_absent() {
        // Exec closes close-on-exec descriptors (the parent sees the exec
        // succeed) before it records the new environment's bounds, and the
        // kernel reads an empty environ until then. Such a candidate is
        // undecided, while a cleared environment is genuinely absent.
        let root = dot_test_support::TempDir::new("proc-boundary-pending").unwrap();
        let boundary = "a".repeat(64);
        let marker = format!("PATH=/bin\0{SESSION_BOUNDARY_ENV}={boundary}\0");

        fake_proc_entry(
            root.path(),
            11,
            Some(b""),
            Some(&stat_with_environ_bounds(11, "S", 1, 0, 0)),
        );
        assert!(matches!(
            process_boundary_in(root.path(), 11, &boundary),
            BoundaryMatch::Pending
        ));

        // A cleared environment: bounds set and equal.
        fake_proc_entry(
            root.path(),
            12,
            Some(b""),
            Some(&stat_with_environ_bounds(12, "S", 1, 900, 900)),
        );
        assert!(matches!(
            process_boundary_in(root.path(), 12, &boundary),
            BoundaryMatch::Absent
        ));

        // A stat too short to carry the bounds (an older kernel) or gone
        // keeps the previous classification.
        fake_proc_entry(
            root.path(),
            13,
            Some(b""),
            Some("13 (sleep) S 1 13 13 0 -1 0"),
        );
        assert!(matches!(
            process_boundary_in(root.path(), 13, &boundary),
            BoundaryMatch::Absent
        ));
        fake_proc_entry(root.path(), 14, Some(b""), None);
        assert!(matches!(
            process_boundary_in(root.path(), 14, &boundary),
            BoundaryMatch::Absent
        ));

        // A nonempty environ never consults the bounds; an unreadable one
        // stays unknown.
        fake_proc_entry(
            root.path(),
            15,
            Some(marker.as_bytes()),
            Some(&stat_with_environ_bounds(15, "S", 1, 0, 0)),
        );
        assert!(matches!(
            process_boundary_in(root.path(), 15, &boundary),
            BoundaryMatch::Matches
        ));
        fake_proc_entry(
            root.path(),
            16,
            None,
            Some(&stat_with_environ_bounds(16, "S", 1, 0, 0)),
        );
        assert!(matches!(
            process_boundary_in(root.path(), 16, &boundary),
            BoundaryMatch::Unknown
        ));

        // A task that is exiting (PF_EXITING) has released, or is about to
        // release, its address space; before 6.14 its environ still opens
        // and reads empty with zero bounds. It will never finish an exec.
        // The flags are a live kernel value with other bits set as well.
        fake_proc_entry(
            root.path(),
            19,
            Some(b""),
            Some(&stat_with_flags(19, "R", 0x0040_4044, 1, 0, 0)),
        );
        assert!(matches!(
            process_boundary_in(root.path(), 19, &boundary),
            BoundaryMatch::Absent
        ));
        // The same flags without PF_EXITING (a task mid-exec) stay Pending,
        // and unparsable flags keep the previous classification.
        fake_proc_entry(
            root.path(),
            20,
            Some(b""),
            Some(&stat_with_flags(20, "R", 0x0040_4040, 1, 0, 0)),
        );
        assert!(matches!(
            process_boundary_in(root.path(), 20, &boundary),
            BoundaryMatch::Pending
        ));
        let garbled = stat_with_environ_bounds(21, "R", 1, 0, 0).replacen(
            " R 1 21 21 0 0 0 ",
            " R 1 21 21 0 0 x ",
            1,
        );
        assert!(
            garbled.contains(" 0 0 x "),
            "flags field not garbled: {garbled}"
        );
        fake_proc_entry(root.path(), 21, Some(b""), Some(&garbled));
        assert!(matches!(
            process_boundary_in(root.path(), 21, &boundary),
            BoundaryMatch::Absent
        ));

        // A zombie has no address space: some kernels let its environ open
        // and read empty, with zero bounds in stat. It will never finish an
        // exec, so it must not hold walks open as Pending.
        for (pid, state) in [(17, "Z"), (18, "X")] {
            fake_proc_entry(
                root.path(),
                pid,
                Some(b""),
                Some(&stat_with_environ_bounds(pid, state, 1, 0, 0)),
            );
            assert!(
                matches!(
                    process_boundary_in(root.path(), pid, &boundary),
                    BoundaryMatch::Absent
                ),
                "state {state}"
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn mid_exec_direct_adoptee_blocks_empty_certification() {
        // The closed-lease flake (CI runs 39112543634 and 39146444551): a
        // reparented orphan still inside exec read back an empty environ on
        // every walk, was classified as markerless, and the session was
        // certified empty with it running. While exec is unfinished the walk
        // must stay open without owning or signaling the candidate.
        // Restores the real procfs root and releases the placeholder
        // leader's registration even if an observation panics, so a failure
        // here cannot leak into parallel tests.
        struct Reset {
            leader: u32,
            registration: u64,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                PROC_BOUNDARY_ROOT.with(|root| root.borrow_mut().take());
                unregister_session_boundary(self.leader, self.registration);
            }
        }

        let root = dot_test_support::TempDir::new("mid-exec-adoptee").unwrap();
        let leader = placeholder_pid(61);
        let candidate = placeholder_pid(62);
        let control = std::sync::Arc::new(std::sync::Mutex::new(NestedControlState::new()));
        let registration = register_session_boundary(leader, &"b".repeat(64), control);
        let reset = Reset {
            leader,
            registration,
        };
        PROC_BOUNDARY_ROOT.with(|slot| *slot.borrow_mut() = Some(root.path().to_path_buf()));
        let snapshot = [
            // The retained leader has exited (a zombie), as in the flake.
            ProcessInfo {
                pid: leader,
                parent: 1,
                group: leader,
                session: leader,
                live: false,
                identity: ProcessIdentity {
                    pid: leader,
                    start: Some(10),
                },
            },
            // The orphan, reparented to this supervisor in its own session.
            ProcessInfo {
                pid: candidate,
                parent: std::process::id(),
                group: candidate,
                session: candidate,
                live: true,
                identity: ProcessIdentity {
                    pid: candidate,
                    start: Some(77),
                },
            },
        ];

        let mid_exec = stat_with_environ_bounds(candidate, "S", std::process::id(), 0, 0);
        fake_proc_entry(root.path(), candidate, Some(b""), Some(&mid_exec));
        let mut session = Session::new(leader);
        let mid_exec_empty = session.observe(&snapshot);
        let owned_mid_exec = session.current.contains_key(&candidate);

        // Once exec has finished with a cleared environment and no lease,
        // the candidate is indistinguishable from a foreign child and the
        // session may certify empty, exactly as before.
        let cleared = stat_with_environ_bounds(candidate, "S", std::process::id(), 900, 900);
        fake_proc_entry(root.path(), candidate, Some(b""), Some(&cleared));
        let cleared_empty = session.observe(&snapshot);

        // An unreaped zombie child that reads like an unfinished exec (empty
        // environ, zero bounds) must not hold the walk open: it never
        // finishes exiting on its own, so it would stall every teardown.
        let zombie = stat_with_environ_bounds(candidate, "Z", std::process::id(), 0, 0);
        fake_proc_entry(root.path(), candidate, Some(b""), Some(&zombie));
        let mut zombie_snapshot = snapshot.clone();
        zombie_snapshot[1].live = false;
        let zombie_empty = Session::new(leader).observe(&zombie_snapshot);
        drop(reset);

        assert!(
            !mid_exec_empty,
            "a mid-exec direct adoptee let the walk certify the session empty"
        );
        assert!(
            !owned_mid_exec,
            "a mid-exec candidate must stay unowned until it can be classified"
        );
        assert!(
            cleared_empty,
            "a finished, cleared-environment foreign child must not block certification"
        );
        assert!(
            zombie_empty,
            "an unreaped zombie direct child must not block certification"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn pending_holds_only_for_a_possible_orphan_and_only_briefly() {
        // Scheduled CI run 39225724568: every live direct child of the
        // supervising process that was mid-exec read as Pending, including
        // the host's ordinary children spawned by unrelated work. A steady
        // stream of them held every concurrent teardown open until its
        // deadline. Only a child that could be an escaped descendant of this
        // session may hold its walks open, and only for a bounded grace.
        struct Reset {
            registrations: Vec<(u32, u64)>,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                PROC_BOUNDARY_ROOT.with(|root| root.borrow_mut().take());
                for (leader, registration) in self.registrations.drain(..) {
                    unregister_session_boundary(leader, registration);
                }
            }
        }

        let root = dot_test_support::TempDir::new("pending-scope").unwrap();
        let leader = placeholder_pid(63);
        let other_leader = placeholder_pid(64);
        let candidate = placeholder_pid(65);
        let register = |pid: u32, token: char| {
            let control = std::sync::Arc::new(std::sync::Mutex::new(NestedControlState::new()));
            (
                pid,
                register_session_boundary(pid, &token.to_string().repeat(64), control),
            )
        };
        let _reset = Reset {
            registrations: vec![register(leader, 'c'), register(other_leader, 'd')],
        };
        PROC_BOUNDARY_ROOT.with(|slot| *slot.borrow_mut() = Some(root.path().to_path_buf()));
        let mid_exec = stat_with_environ_bounds(candidate, "S", std::process::id(), 0, 0);
        fake_proc_entry(root.path(), candidate, Some(b""), Some(&mid_exec));
        // SAFETY: getsid takes a PID (0 = this process) and no pointers.
        let host_session = u32::try_from(unsafe { libc::getsid(0) }).unwrap();
        let snapshot = |session: u32| {
            [
                ProcessInfo {
                    pid: leader,
                    parent: 1,
                    group: leader,
                    session: leader,
                    live: false,
                    identity: ProcessIdentity {
                        pid: leader,
                        start: Some(10),
                    },
                },
                ProcessInfo {
                    pid: candidate,
                    parent: std::process::id(),
                    group: session,
                    session,
                    live: true,
                    identity: ProcessIdentity {
                        pid: candidate,
                        start: Some(77),
                    },
                },
            ]
        };

        // The closed-lease orphan's shape: its own new session. Still held,
        // and only now does the grace clock start.
        let mut held = Session::new(leader);
        let own_session = held.observe(&snapshot(candidate));
        let clock_started = held.pending_since.is_some();
        // While the leader is still alive the walk is not empty anyway, so
        // the candidate must not spend the grace.
        let mut live_leader = snapshot(candidate);
        live_leader[0].live = true;
        let mut busy = Session::new(leader);
        let busy_empty = busy.observe(&live_leader);
        let busy_clock = busy.pending_since;
        // The host's ordinary child: the supervisor's own session, which no
        // owned descendant can ever join.
        let host_child = Session::new(leader).observe(&snapshot(host_session));
        // A member of another live owned session: that session's teardown
        // owns it.
        let other_member = Session::new(leader).observe(&snapshot(other_leader));
        // A possible orphan still mid-exec after the grace no longer holds
        // the walk open.
        let mut expired = Session::new(leader);
        expired.pending_since = Instant::now().checked_sub(PENDING_ADOPTION_GRACE);
        let after_grace = expired.observe(&snapshot(candidate));

        assert!(
            !own_session,
            "a mid-exec possible orphan must hold the walk open"
        );
        assert!(clock_started, "the hold did not start the grace clock");
        assert!(!busy_empty, "a walk with a live leader certified empty");
        assert!(
            busy_clock.is_none(),
            "a hold during a non-empty walk spent the grace"
        );
        assert!(
            host_child,
            "a mid-exec host-session child held the walk open"
        );
        assert!(
            other_member,
            "another owned session's mid-exec member held the walk open"
        );
        assert!(
            after_grace,
            "a Pending candidate held the walk open past its grace"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_stat_exited_reads_past_tricky_comm() {
        // Comm may contain parens, spaces, and even `") X "` or
        // `") Z 0 -1 -1 "`: the state and topology must come from after the
        // LAST comm terminator, exactly like the topology parser (a
        // comm-content match would skip a live row).
        assert!(!proc_stat_exited(
            b"123 (nested ) X ) R 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 77"
        ));
        assert!(!proc_stat_exited(
            b"123 (a ) Z 0 -1 -1 b) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 77"
        ));
        assert!(proc_stat_exited(
            b"456 (dot) X 0 -1 -1 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0"
        ));
        assert!(!proc_stat_exited(b"123 (truncated"));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_stat_rows_reaped_mid_read_are_exited() {
        // The kernel samples the state before it fills in ppid, pgrp, and
        // session, which it can only do while the task still has signal
        // state. A task reaped in between keeps its last state beside the
        // placeholder `0 -1 -1`. Row captured from a reaping storm.
        for state in ["Z", "R", "S", "D", "x"] {
            let stat = format!(
                "1073373 (python3.12) {state} 0 -1 -1 0 -1 4227148 215 0 0 0 0 0 0 0 20 0 0 0 437730334 0 0 0 0 0 0 0 0 0 0 0 0 1 0 0 17 74 0 0 0 0 0 0 0 0 0 0 0 0 0\n"
            );
            assert!(proc_stat_exited(stat.as_bytes()), "state {state}");
        }
        // A live zombie still reports its real topology and is not exited.
        assert!(!proc_stat_exited(
            b"77 (sleep) Z 1 77 77 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0"
        ));
        // Only the full placeholder triple proves the exit; a lone -1 is a
        // corrupt live row that must keep failing closed.
        assert!(!proc_stat_exited(
            b"77 (sleep) S 1 -1 -1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0"
        ));
        assert!(!proc_stat_exited(
            b"77 (sleep) S 0 77 -1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0"
        ));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_vanished_classifies_exit_races() {
        // ESRCH: the process exited between open and read.
        assert!(proc_process_vanished(&std::io::Error::from_raw_os_error(
            libc::ESRCH
        )));
        // ENOENT: the process was already gone at open.
        assert!(proc_process_vanished(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
        // Anything else is a partial view, not churn.
        assert!(!proc_process_vanished(&std::io::Error::from_raw_os_error(
            libc::EACCES
        )));
        assert!(!proc_process_vanished(&std::io::Error::from_raw_os_error(
            libc::EISDIR
        )));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_snapshot_skips_exit_races() {
        struct ResetEsrchRoot;
        impl Drop for ResetEsrchRoot {
            fn drop(&mut self) {
                *FORCE_FAKE_PROC_STAT_ESRCH_ROOT
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = None;
            }
        }
        let root = dot_test_support::TempDir::new("esrch-proc-snapshot").unwrap();
        let process = root.path().join("123");
        std::fs::create_dir(&process).unwrap();
        // A well-formed row whose read races its exit: the seam reports ESRCH.
        std::fs::write(
            process.join("stat"),
            b"123 (stat) R 1 123 123 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 100 0 0",
        )
        .unwrap();
        *FORCE_FAKE_PROC_STAT_ESRCH_ROOT
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(root.path().to_path_buf());
        let _reset = ResetEsrchRoot;
        let snapshot = proc_process_snapshot(root.path(), Instant::now() + Duration::from_secs(5));
        assert!(snapshot.is_some(), "an exit race failed the whole snapshot");
        assert!(snapshot.unwrap().is_empty(), "an exit race was not skipped");
    }

    #[test]
    fn proc_foreign_classifies_permission_denied() {
        assert!(proc_process_foreign(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(proc_process_foreign(&std::io::Error::from_raw_os_error(
            libc::EACCES
        )));
        assert!(!proc_process_foreign(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
    }

    /// Heap allocations made by the current thread. Allocation-sensitive
    /// paths assert their per-call budget through this counter; it is
    /// thread-local so parallel tests cannot perturb a measurement.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn thread_allocations() -> u64 {
        THREAD_ALLOCATIONS.with(std::cell::Cell::get)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    thread_local! {
        static THREAD_ALLOCATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    /// Counts every allocation on the calling thread and defers to the
    /// system allocator. The const thread-local has no destructor, so
    /// counting never allocates; `try_with` tolerates thread teardown.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    struct CountingAllocator;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn count_allocation() {
        let _ = THREAD_ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
    }

    // SAFETY: every method forwards unchanged to the system allocator.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            count_allocation();
            unsafe { std::alloc::System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
            count_allocation();
            unsafe { std::alloc::System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(
            &self,
            ptr: *mut u8,
            layout: std::alloc::Layout,
            new_size: usize,
        ) -> *mut u8 {
            count_allocation();
            unsafe { std::alloc::System.realloc(ptr, layout, new_size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            unsafe { std::alloc::System.dealloc(ptr, layout) }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    /// Build a fake procfs root with `count` live rows (PIDs from 1000).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn fake_proc_root(name: &str, count: u32) -> dot_test_support::TempDir {
        let root = dot_test_support::TempDir::new(name).unwrap();
        for pid in 1000..1000 + count {
            let process = root.path().join(pid.to_string());
            std::fs::create_dir(&process).unwrap();
            std::fs::write(
                process.join("stat"),
                format!("{pid} (stat) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 {pid} 0 0"),
            )
            .unwrap();
        }
        root
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn fake_proc_expected(count: u32) -> Vec<ProcessInfo> {
        (1000..1000 + count)
            .map(|pid| ProcessInfo {
                pid,
                parent: 1,
                group: pid,
                session: pid,
                live: true,
                identity: ProcessIdentity {
                    pid,
                    start: Some(u64::from(pid)),
                },
            })
            .collect()
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_snapshot_allocations_do_not_scale_with_the_table() {
        // Parallel supervisors each walk the whole table on completion. A
        // per-row allocation put those walks behind the static allocator's
        // global lock, so one busy host serialized every parallel hook's
        // completion. The walk must allocate a fixed handful of buffers
        // plus amortized result growth, independent of the row count.
        fn walk_allocations(root: &Path) -> (u64, usize) {
            let before = thread_allocations();
            let snapshot = proc_process_snapshot(root, Instant::now() + Duration::from_secs(30))
                .expect("fake table walk");
            (thread_allocations() - before, snapshot.len())
        }
        let small = fake_proc_root("proc-alloc-small", 50);
        let large = fake_proc_root("proc-alloc-large", 1500);
        let (small_allocations, small_rows) = walk_allocations(small.path());
        let (large_allocations, large_rows) = walk_allocations(large.path());
        assert_eq!((small_rows, large_rows), (50, 1500));
        // 30x the rows may add only the result vector's doubling steps.
        assert!(
            large_allocations <= small_allocations + 8,
            "table walk allocations scale with rows: {small_allocations} for 50, \
             {large_allocations} for 1500"
        );
        assert!(
            large_allocations < 64,
            "table walk allocated {large_allocations} times for 1500 rows"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn empty_nested_control_poll_does_not_allocate() {
        // Every session's control worker polls each millisecond; a heap
        // buffer per poll contended the global allocator lock across
        // parallel sessions.
        let (receiver, _sender) = std::os::unix::net::UnixDatagram::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        let before = thread_allocations();
        for _ in 0..100 {
            assert!(matches!(receive_nested_registration(&receiver), Ok(None)));
        }
        assert_eq!(
            thread_allocations() - before,
            0,
            "an empty control poll allocated"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_snapshot_spans_multiple_directory_reads() {
        // Long non-process names overflow the reusable record buffer many
        // times over, so every row must survive the buffer refills.
        let root = fake_proc_root("proc-multi-read", 64);
        for index in 0..400 {
            std::fs::write(root.path().join(format!("{index:0>200}x")), b"").unwrap();
        }
        let mut snapshot =
            proc_process_snapshot(root.path(), Instant::now() + Duration::from_secs(30))
                .expect("multi-read walk");
        snapshot.sort_by_key(|process| process.pid);
        assert_eq!(snapshot, fake_proc_expected(64));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn session_snapshot_reports_the_same_members_as_the_full_walk() {
        // A leader with a member in its own group, one in a group of its own,
        // a zombie, and a child that left the session.
        let root = dot_test_support::TempDir::new("session-snapshot").unwrap();
        let ready = root.path().join("ready");
        let script = r#"
import os, sys, time
def child(prepare):
    pid = os.fork()
    if pid == 0:
        prepare()
        time.sleep(60)
        os._exit(0)
    return pid
pids = [child(lambda: None), child(lambda: os.setpgid(0, 0)), child(lambda: os._exit(0)), child(os.setsid)]
os.waitid(os.P_PID, pids[2], os.WEXITED | os.WNOWAIT)
while os.getpgid(pids[1]) != pids[1] or os.getsid(pids[3]) != pids[3]:
    time.sleep(0.01)
with open(sys.argv[1] + ".new", "w") as ready:
    ready.write(" ".join(map(str, pids)))
os.rename(sys.argv[1] + ".new", sys.argv[1])
time.sleep(60)
"#;
        let mut command = Command::new("/usr/bin/python3");
        command
            .args(["-c", script])
            .arg(&ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut owned = spawn_owned_session(command).unwrap().into_live().unwrap();
        let leader = owned.child().id();
        let pids = poll_until(Instant::now() + Duration::from_secs(20), || {
            Ok(std::fs::read_to_string(&ready).ok())
        })
        .unwrap();
        let pids: Vec<u32> = pids.split(' ').map(|pid| pid.parse().unwrap()).collect();

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut members = session_snapshot(leader, deadline).unwrap();
        let mut expected = process_snapshot(deadline).unwrap();
        expected.retain(|process| process.session == leader);
        members.sort_by_key(|process| process.pid);
        expected.sort_by_key(|process| process.pid);
        // SAFETY: positive PID of a direct descendant that the test started.
        unsafe { libc::kill(pids[3] as i32, libc::SIGKILL) };
        let stopped = owned.stop(libc::SIGKILL);

        assert_eq!(members, expected);
        let mut found: Vec<u32> = members.iter().map(|process| process.pid).collect();
        found.sort_unstable();
        let mut own = vec![leader, pids[0], pids[1], pids[2]];
        own.sort_unstable();
        assert_eq!(found, own, "the session's processes, dead one included");
        assert!(stopped.is_ok(), "{stopped:?}");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn only_a_known_other_session_rules_a_process_out() {
        let own = std::process::id();
        // SAFETY: getsid takes a PID and no pointers.
        let session = unsafe { libc::getsid(0) } as u32;
        assert!(!in_another_session(own, session));
        assert!(in_another_session(own, session + 1));
        // No such process, and a PID that no process can have.
        assert!(!in_another_session(1 << 30, session));
        assert!(!in_another_session(u32::MAX, session));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn a_ruled_out_process_is_not_read() {
        let root = fake_proc_root("proc-ruled-out", 3);
        // Unreadable as a stat row, so that reading it fails the walk.
        std::fs::create_dir(root.path().join("77")).unwrap();
        std::fs::write(root.path().join("77/stat"), b"broken").unwrap();
        let deadline = || Instant::now() + Duration::from_secs(5);
        let mut rows = proc_process_rows(root.path(), deadline(), |pid| pid == 77).unwrap();
        rows.sort_by_key(|process| process.pid);
        assert_eq!(rows, fake_proc_expected(3));
        assert!(proc_process_snapshot(root.path(), deadline()).is_none());
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_snapshot_rejects_an_unlistable_root() {
        let scope = dot_test_support::TempDir::new("proc-unlistable").unwrap();
        let file = scope.path().join("not-a-directory");
        std::fs::write(&file, b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(proc_process_snapshot(&file, deadline).is_none());
        assert!(proc_process_snapshot(&scope.path().join("missing"), deadline).is_none());
        // A FIFO root must fail at open like `opendir`, not block waiting
        // for a writer. Walk on a helper thread so a regression fails the
        // bounded wait instead of hanging the suite.
        let fifo = scope.path().join("fifo");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo reads one NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(proc_process_snapshot(&fifo, deadline).is_none());
        });
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(10)),
            Ok(true),
            "a FIFO root blocked or produced a snapshot"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_stat_parse_requires_every_topology_field() {
        let zombie = parse_proc_process(9, b"9 (z) Z 1 9 9 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 55 0 0")
            .expect("zombie row");
        assert!(!zombie.live);
        assert_eq!(zombie.identity.start, Some(55));
        // Missing the start tick (index 19) or a non-numeric topology field
        // is a corrupt read, never a partial identity.
        assert_eq!(
            parse_proc_process(9, b"9 (z) S 1 9 9 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0"),
            None
        );
        assert_eq!(
            parse_proc_process(9, b"9 (z) S 1 x 9 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 55"),
            None
        );
        assert_eq!(parse_proc_process(9, b"9 (z) "), None);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn concurrent_proc_snapshots_stay_complete() {
        // Stress the per-walk buffers: parallel walks share no state and
        // must each return the exact fake table. One live walk per thread
        // also runs concurrently and must include this process; live walks
        // cost a full host table each, so they stay few enough not to
        // starve timing-sensitive tests running beside this one.
        let root = fake_proc_root("proc-concurrent", 300);
        let expected = fake_proc_expected(300);
        let own = std::process::id();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    // Each walk gets its own budget: the deadline is checked
                    // only at walk start, and a starved runner must not let
                    // earlier walks spend a later walk's allowance.
                    let budget = || Instant::now() + Duration::from_secs(30);
                    for _ in 0..20 {
                        let mut fake = proc_process_snapshot(root.path(), budget())
                            .expect("concurrent fake walk");
                        fake.sort_by_key(|process| process.pid);
                        assert_eq!(fake, expected);
                    }
                    let live = proc_process_snapshot(Path::new("/proc"), budget())
                        .expect("concurrent live walk");
                    assert!(
                        live.iter()
                            .any(|process| process.pid == own && process.live),
                        "a concurrent live walk missed this process"
                    );
                });
            }
        });
    }

    /// Run the test `name` again in a process of its own, because it adopts
    /// orphans, claims every child, or looks at all descriptors. False in that
    /// process.
    fn ran_apart(name: &str) -> bool {
        const HELPER: &str = "DOT_ORPHAN_REAP_HELPER";
        if std::env::var_os(HELPER).is_some() {
            return false;
        }
        // It runs for seconds, beside tests whose leases it must not inherit.
        let pass = fork_pass();
        let helper = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("cleanup::tests::{name}"), "--nocapture"])
            .env(HELPER, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        drop(pass);
        let output = helper.unwrap().wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{:?}:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    /// Bash that leaves orphans until the file `$1` is there: every second one
    /// starts its own session, so nothing connects it to the command. Slowly,
    /// because the load can disturb the timing of the tests beside it.
    #[cfg(target_os = "linux")]
    const ORPHANS: &str = "for ((i = 0; i < 6000; i++)); do [[ -e $1 ]] && exit 0; \
         ( sleep 0.01 & ); ( setsid sleep 0.01 & ); ((i == 20)) && : >\"$1.many\"; \
         sleep 0.01; done; exit 1";

    #[test]
    #[cfg(target_os = "linux")]
    fn orphans_are_reaped_while_a_command_still_runs() {
        if ran_apart("orphans_are_reaped_while_a_command_still_runs") {
            return;
        }
        own_every_child();
        let scope = dot_test_support::TempDir::new("orphan-reap").unwrap();
        let stop = scope.path().join("stop");
        let mut command = Command::new(dot_test_support::bash());
        // It leaves its orphans and then waits, so nothing else reaps them.
        command
            .args([
                "-c",
                &format!("trap 'exec sleep 60' EXIT; {ORPHANS}"),
                "orphans",
            ])
            .arg(&stop);
        let many = scope.path().join("stop.many");
        let zombies = || {
            let all = process_snapshot(Instant::now() + Duration::from_secs(20)).unwrap();
            let own = std::process::id();
            all.iter()
                .filter(|process| process.parent == own && !process.live)
                .count()
        };
        let mut none_left = 0;
        let end = supervise_session(
            command,
            Some(Instant::now() + Duration::from_secs(50)),
            |_| {
                if !stop.exists() && many.exists() {
                    std::fs::write(&stop, b"")?;
                } else if stop.exists() {
                    // More than one pass, because the last ones end a bit later.
                    std::thread::sleep(Duration::from_millis(50));
                    none_left = if zombies() == 0 { none_left + 1 } else { 0 };
                    if none_left == 10 {
                        return Err(std::io::Error::other("no zombie is left"));
                    }
                }
                Ok(())
            },
        );
        let end = end.map(|_| ()).map_err(|error| error.to_string());
        assert_eq!(end, Err("no zombie is left".to_string()));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn reaping_orphans_never_takes_a_status_that_someone_waits_for() {
        if ran_apart("reaping_orphans_never_takes_a_status_that_someone_waits_for") {
            return;
        }
        own_every_child();
        adopt_descendants().unwrap();
        let scope = dot_test_support::TempDir::new("orphan-reap-race").unwrap();
        let stop = scope.path().join("stop");
        let limit = Instant::now() + Duration::from_secs(100);
        let deadline = Some(limit);
        let mut orphans = Command::new(dot_test_support::bash());
        orphans.args(["-c", ORPHANS, "orphans"]).arg(&stop);
        let exit = |status: i32| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", &format!("exit {status}")]);
            command
        };
        let code = |end: std::io::Result<SessionEnd>| match end {
            Ok(SessionEnd::Exited(status)) => status.code(),
            other => panic!("the status is gone: {other:?}"),
        };
        let done = std::sync::atomic::AtomicBool::new(false);
        let reaped = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|threads| {
            let churner = threads.spawn(|| supervise_session(orphans, deadline, |_| Ok(())));
            // Far more often than a supervisor does it.
            threads.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    if reap_if_orphan(None) == EndedChild::Orphan {
                        reaped.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    std::thread::yield_now();
                }
            });
            let workers: Vec<_> = (1..=4)
                .map(|worker| {
                    threads.spawn(move || {
                        for round in 0..12 {
                            let status = worker * 10 + round % 10;
                            let session = supervise_session(exit(status), deadline, |_| Ok(()));
                            assert_eq!(code(session), Some(status));
                            let foreground = supervise_child(exit(status), deadline, |_| Ok(()));
                            assert_eq!(code(foreground), Some(status));
                            let missing = Command::new("/unavailable/dot-orphan-reap");
                            let error = supervise_session(missing, deadline, |_| Ok(()));
                            let error = error.expect_err("a missing program has started");
                            assert_eq!(target_exec_status(&error), Some(127), "{error}");
                        }
                    })
                })
                .collect();
            let results: Vec<_> = workers.into_iter().map(|worker| worker.join()).collect();
            // Not while the workers run: nothing is reaped during a launch, and
            // on a slow host one of them is launching nearly all the time.
            let enough = || reaped.load(std::sync::atomic::Ordering::SeqCst) > 20;
            let enough = poll_until(limit, || Ok(enough().then_some(())));
            std::fs::write(&stop, b"").unwrap();
            let churned = churner.join();
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(results.iter().all(std::result::Result::is_ok));
            enough.expect("no orphan is reaped");
            assert_eq!(code(churned.unwrap()), Some(0));
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_program_that_starts_slowly_survives_the_end_of_another_command() {
        if ran_apart("a_program_that_starts_slowly_survives_the_end_of_another_command") {
            return;
        }
        // The first command is still being started when the second one forks, so
        // the second one gets a copy of its lease. It keeps that until it runs
        // its program, long after the first command has ended and longer than the
        // end of a session waits for its own processes. That is past the deadline
        // of the first command too, which has ended in time.
        //
        // The end also takes several walks over the process table, which count
        // against its limits. Where they use all of it, try with more time. The
        // second command must survive each time.
        let attempts = [3, 6, 9];
        for seconds in attempts {
            let (first, second) = end_beside_a_slow_start(Duration::from_secs(seconds));
            let seen = format!("{seconds} s: first {first:?}, second {second:?}");
            let code = |end: &std::io::Result<SessionEnd>| match end {
                Ok(SessionEnd::Exited(status)) => status.code(),
                _ => None,
            };
            assert_eq!(code(&second), Some(7), "{seen}");
            if code(&first) == Some(0) || Some(&seconds) == attempts.last() {
                assert_eq!(code(&first), Some(0), "{seen}");
                return;
            }
        }
    }

    /// Run a command that ends at once and has nearly `start` for it, beside one
    /// that takes `start` to run its program and ends with 7.
    #[cfg(target_os = "linux")]
    fn end_beside_a_slow_start(
        start: Duration,
    ) -> (std::io::Result<SessionEnd>, std::io::Result<SessionEnd>) {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt as _;

        let deadline = Some(Instant::now() + Duration::from_secs(50));
        let (starts_reader, starts_writer) = internal_stream_pair().unwrap();
        let (forked_reader, forked_writer) = internal_stream_pair().unwrap();
        // If one of the two fails, the other must not wait for ever.
        for reader in [&starts_reader, &forked_reader] {
            let limit = Some(Duration::from_secs(20));
            reader.set_read_timeout(limit).unwrap();
        }
        let done = |count: isize| match count {
            1 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        };
        // SAFETY: both are async-signal-safe and use one local byte.
        let tell = move |to: i32| done(unsafe { libc::write(to, [1u8].as_ptr().cast(), 1) });
        let hear = move |from: i32| done(unsafe { libc::read(from, [0u8].as_mut_ptr().cast(), 1) });
        let exit = |status: i32| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", &format!("exit {status}")]);
            command
        };
        let mut first = exit(0);
        let mut second = exit(7);
        let (starts, forked) = (starts_writer.as_raw_fd(), forked_reader.as_raw_fd());
        // SAFETY: both callbacks use only system calls that are allowed there.
        unsafe {
            first.pre_exec(move || {
                tell(starts)?;
                hear(forked)
            });
            let forked = forked_writer.as_raw_fd();
            second.pre_exec(move || {
                tell(forked)?;
                libc::usleep(start.as_micros() as libc::useconds_t);
                Ok(())
            });
        }
        std::thread::scope(|threads| {
            let first = {
                let deadline = Some(Instant::now() + start - Duration::from_millis(500));
                threads.spawn(move || supervise_session(first, deadline, |_| Ok(())))
            };
            hear(starts_reader.as_raw_fd()).unwrap();
            // The standard library closes its own pipe to the first child right
            // after that fork. A copy of it would hold the first start up until
            // the second program runs, and nothing shows when it is closed.
            std::thread::sleep(Duration::from_millis(300));
            let second = supervise_session(second, deadline, |_| Ok(()));
            (first.join().unwrap(), second)
        })
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_child_that_can_have_an_owner_is_no_orphan() {
        if ran_apart("a_child_that_can_have_an_owner_is_no_orphan") {
            return;
        }
        let ended = || {
            let child = Command::new("true").spawn().unwrap();
            poll_until(Instant::now() + Duration::from_secs(20), || {
                exited(&child).map(|done| done.then_some(()))
            })
            .unwrap();
            child
        };
        // Nobody has said that every child is known here.
        let mut foreign = ended();
        reap_orphans();
        assert!(foreign.wait().unwrap().success());

        let mut child = ended();
        let launch = StatusChildLaunch::begin();
        let id = child.id();
        for asked in [None, Some(id)] {
            let found = reap_if_orphan(asked);
            assert_eq!(
                found,
                EndedChild::Launching,
                "it can be the one that is started"
            );
        }
        let registration = StatusChildRegistration::new(child.id());
        drop(launch);
        for asked in [None, Some(id)] {
            assert_eq!(reap_if_orphan(asked), EndedChild::Owned);
        }
        assert!(child.wait().unwrap().success());
        drop(registration);

        // Not known to be anyone's: its status is gone after that.
        let mut orphan = ended();
        assert_eq!(reap_if_orphan(None), EndedChild::Orphan);
        assert_eq!(reap_if_orphan(None), EndedChild::Nothing);
        let error = orphan.wait().expect_err("the orphan is still there");
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn orphans_are_reaped_behind_a_child_whose_owner_waits_late() {
        if ran_apart("orphans_are_reaped_behind_a_child_whose_owner_waits_late") {
            return;
        }
        own_every_child();
        let start = || Command::new("true").spawn().unwrap();
        let mut owned = start();
        let registration = StatusChildRegistration::new(owned.id());
        let mut orphans: Vec<_> = (0..5).map(|_| start()).collect();
        // It stands in the way: without a number the kernel shows this one.
        poll_until(Instant::now() + Duration::from_secs(20), || {
            Ok((reap_if_orphan(None) == EndedChild::Owned).then_some(()))
        })
        .unwrap();
        poll_until(Instant::now() + Duration::from_secs(20), || {
            reap_orphans();
            let left = |orphan: &Child| Path::new(&format!("/proc/{}", orphan.id())).exists();
            Ok((!orphans.iter().any(left)).then_some(()))
        })
        .unwrap();
        for orphan in &mut orphans {
            assert!(orphan.wait().is_err());
        }
        assert!(owned.wait().unwrap().success());
        drop(registration);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn orphans_are_reaped_behind_late_owners_that_take_turns() {
        if ran_apart("orphans_are_reaped_behind_late_owners_that_take_turns") {
            return;
        }
        own_every_child();
        let limit = Instant::now() + Duration::from_secs(50);
        let mut orphans: Vec<_> = (0..5)
            .map(|_| Command::new("true").spawn().unwrap())
            .collect();
        let left = || {
            let exists = |orphan: &Child| Path::new(&format!("/proc/{}", orphan.id())).exists();
            orphans.iter().any(exists)
        };
        let arrived = std::sync::atomic::AtomicUsize::new(0);
        // Not a barrier, which would wait for ever for a thread that has failed.
        let meet = |count: usize| {
            arrived.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let all = || arrived.load(std::sync::atomic::Ordering::SeqCst) >= count;
            poll_until(limit, || Ok(all().then_some(()))).unwrap();
        };
        let turn = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|threads| {
            for own_turn in 0..2 {
                let (left, meet, turn) = (&left, &meet, &turn);
                threads.spawn(move || {
                    // The kernel shows each thread its own children first.
                    let mut owned = Command::new("true").spawn().unwrap();
                    let registration = StatusChildRegistration::new(owned.id());
                    poll_until(limit, || Ok(exited(&owned)?.then_some(()))).unwrap();
                    meet(2);
                    while left() && Instant::now() < limit {
                        if turn.load(std::sync::atomic::Ordering::SeqCst) % 2 == own_turn {
                            std::thread::sleep(ORPHAN_REAP_INTERVAL + Duration::from_millis(5));
                            reap_orphans();
                            turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    meet(4);
                    assert!(owned.wait().unwrap().success());
                    drop(registration);
                });
            }
        });
        assert!(!left(), "orphans stay behind two owners");
        for orphan in &mut orphans {
            assert!(orphan.wait().is_err());
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn parallel_completions_do_not_wait_for_unrelated_churn() {
        // Parallel hook sessions must complete while an unrelated session
        // keeps orphaning children onto this subreaper. The churner runs
        // until the test releases it, so every short session returning
        // first proves completion is not coupled to the churn ending.
        // Becoming a subreaper is process-wide, so run in a helper process
        // that cannot reparent other tests' descendants.
        const HELPER: &str = "DOT_PARALLEL_COMPLETION_CHURN_HELPER";
        if std::env::var_os(HELPER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cleanup::tests::parallel_completions_do_not_wait_for_unrelated_churn",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "parallel completion churn helper failed with {:?}:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adopt_descendants().unwrap();
        let scope = dot_test_support::TempDir::new("parallel-completion-churn").unwrap();
        let started = scope.path().join("started");
        let release = scope.path().join("release");
        // Release the churner on every exit path, including a panicking
        // assertion, so a failure cannot leave it running to its cap.
        struct Release(PathBuf);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, b"");
            }
        }
        let release_guard = Release(release.clone());
        let mut churn = Command::new(dot_test_support::bash());
        // Mark the start only after several orphans exist, so the sessions
        // below always overlap real churn. The iteration cap bounds a run
        // whose release never arrives.
        churn
            .arg("-c")
            .arg(
                "for ((i = 0; i < 6000; i++)); do [[ -e $2 ]] && exit 0; \
                 ( sleep 0.01 & ); ((i == 5)) && : >\"$1\"; sleep 0.005; done; exit 1",
            )
            .arg("churn")
            .arg(&started)
            .arg(&release);
        let deadline = Instant::now() + Duration::from_secs(60);
        let churner =
            std::thread::spawn(move || supervise_session(churn, Some(deadline), |_| Ok(())));
        poll_until(Instant::now() + Duration::from_secs(20), || {
            Ok(started.exists().then_some(()))
        })
        .expect("churner never started");
        let ends = std::thread::scope(|scope| {
            let workers = (0..8)
                .map(|_| {
                    scope.spawn(move || {
                        (0..3)
                            .map(|_| {
                                supervise_session(Command::new("true"), Some(deadline), |_| Ok(()))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().expect("session worker panicked"))
                .collect::<Vec<_>>()
        });
        let churn_live = !churner.is_finished();
        drop(release_guard);
        let churn_end = churner.join().expect("churner panicked");
        assert_eq!(ends.len(), 24);
        for end in &ends {
            assert!(
                matches!(end, Ok(SessionEnd::Exited(status)) if status.success()),
                "a parallel session did not complete normally: {end:?}"
            );
        }
        assert!(
            churn_live,
            "the churner ended before the sessions completed"
        );
        assert!(
            matches!(churn_end, Ok(SessionEnd::Exited(status)) if status.success()),
            "the churner was not released: {churn_end:?}"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_snapshot_denied_entry_is_platform_scoped() {
        struct ResetDenied;
        impl Drop for ResetDenied {
            fn drop(&mut self) {
                *FORCE_FAKE_PROC_STAT_DENIED
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = None;
            }
        }
        let root = dot_test_support::TempDir::new("denied-proc-snapshot").unwrap();
        let readable = root.path().join("123");
        std::fs::create_dir(&readable).unwrap();
        std::fs::write(
            readable.join("stat"),
            b"123 (stat) R 1 123 123 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 100 0 0",
        )
        .unwrap();
        let denied = root.path().join("456");
        std::fs::create_dir(&denied).unwrap();
        let denied_stat = denied.join("stat");
        std::fs::write(
            &denied_stat,
            b"456 (stat) R 1 456 456 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 200 0 0",
        )
        .unwrap();
        *FORCE_FAKE_PROC_STAT_DENIED
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(denied_stat);
        let _reset = ResetDenied;
        let snapshot = proc_process_snapshot(root.path(), Instant::now() + Duration::from_secs(5));
        #[cfg(target_os = "android")]
        assert_eq!(
            snapshot,
            Some(vec![ProcessInfo {
                pid: 123,
                parent: 1,
                group: 123,
                session: 123,
                live: true,
                identity: ProcessIdentity {
                    pid: 123,
                    start: Some(100),
                },
            }]),
            "a foreign-app denial must skip one row, not fail the snapshot"
        );
        // Linux has setuid transitions, so an unreadable stat stays a
        // fail-closed partial view there.
        #[cfg(not(target_os = "android"))]
        assert!(
            snapshot.is_none(),
            "a denied stat must fail the snapshot closed on Linux"
        );
    }

    #[test]
    fn snapshot_deadline_covers_child_that_closes_stdout_early() {
        let root = dot_test_support::TempDir::new("snapshot-deadline").unwrap();
        let marker = root.path().join("pid");
        let mut command = Command::new(dot_test_support::bash());
        command
            .args([
                "-c",
                "echo $$ >\"$1\"; exec >/dev/null; exec sleep 4",
                "snapshot",
            ])
            .arg(&marker);
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            send.send(snapshot(command, Instant::now() + Duration::from_secs(1)))
                .unwrap();
        });
        let observed = receive.recv_timeout(Duration::from_secs(3));
        worker.join().unwrap();
        assert!(
            observed.is_ok(),
            "snapshot EOF bypassed the bounded child wait"
        );
        assert!(observed.unwrap().is_none());
    }

    #[test]
    fn pid_rule_matches_shell() {
        // `^[1-9][0-9]*$`: positive, no leading zero.
        for good in ["1", "9", "123", "9773"] {
            assert!(valid_pid(good), "{good:?}");
        }
        for bad in ["", "0", "01", "007", "-1", "12a", " 1", "1 "] {
            assert!(!valid_pid(bad), "{bad:?}");
        }
    }

    #[test]
    fn empty_path_is_usage_error() {
        let mut registry = Registry::new();
        let err = registry
            .register_path(Path::new(""))
            .expect_err("empty path");
        assert!(matches!(err, Error::Usage { .. }), "{err:?}");
        assert_eq!(registry.path_count(), 0);
    }

    #[test]
    fn remove_missing_path_succeeds_like_rm_rf() {
        let mut registry = Registry::new();
        let missing = PathBuf::from("dot-cleanup-definitely-missing-xyz");
        assert!(!missing.exists());
        registry.remove_path(&missing).expect("missing ok");
    }

    #[test]
    fn remove_unregisters_first_then_deletes() {
        let dir = std::env::temp_dir().join(format!("dot-cleanup-remove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).expect("setup");
        std::fs::write(dir.join("sub").join("f"), b"x").expect("setup");
        let mut registry = Registry::new();
        registry.register_path(&dir).expect("register");
        registry.remove_path(&dir).expect("remove");
        assert!(!dir.exists());
        assert_eq!(registry.path_count(), 0);
    }

    #[test]
    fn symlink_removes_link_not_target() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let base =
                std::env::temp_dir().join(format!("dot-cleanup-link-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).expect("setup");
            let target = base.join("target");
            std::fs::write(&target, b"data").expect("setup");
            let link = base.join("link");
            symlink(&target, &link).expect("symlink");
            let mut registry = Registry::new();
            registry.remove_path(&link).expect("remove link");
            assert!(std::fs::symlink_metadata(&link).is_err());
            assert_eq!(std::fs::read(&target).expect("target survives"), b"data");
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn failed_removal_re_registers() {
        // Make removal fail portably: a file inside a read-only dir.
        // (As root the removal may still succeed; the contract then is
        // the mirror image. Assert the disjunction so the test holds
        // for both.)
        let base = std::env::temp_dir().join(format!("dot-cleanup-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("setup");
        let inner = base.join("inner");
        std::fs::write(&inner, b"x").expect("setup");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        }
        let mut registry = Registry::new();
        registry.register_path(&inner).expect("register");
        let removed = registry.remove_path(&inner).is_ok();
        // Restore permissions so the temp dir always cleans up.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755));
        }
        if removed {
            // Succeeded (e.g. running as root): unregistered, gone.
            assert!(!inner.exists());
            assert_eq!(registry.path_count(), 0);
        } else {
            // Failed: still owned (re-registered), still present.
            assert!(inner.exists());
            assert_eq!(registry.path_count(), 1);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cleanup_is_idempotent_and_drains() {
        let mut registry = Registry::new();
        let dir = std::env::temp_dir().join(format!("dot-cleanup-idem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("setup");
        registry.register_path(&dir).expect("register");
        registry.cleanup();
        registry.cleanup();
        assert!(!dir.exists());
        assert_eq!(registry.path_count(), 0);
    }

    #[test]
    fn resolve_entry_stdio_mask_prefers_the_captured_bitmap() {
        let captured = ENTRY_STDIO_INITIALIZED | 0b011;
        assert_eq!(resolve_entry_stdio_mask(captured), captured);
        let closed = ENTRY_STDIO_INITIALIZED;
        assert_eq!(resolve_entry_stdio_mask(closed), closed);
    }

    /// The lease of a session tells whether its programs have ended, so no
    /// program of another launch may have a copy. Where making a descriptor and
    /// marking it close-on-exec are two steps, a launch in between passed it on,
    /// and a hook was blamed for a program of its neighbour.
    #[test]
    fn a_program_gets_no_descriptor_of_a_launch_beside_it() {
        if ran_apart("a_program_gets_no_descriptor_of_a_launch_beside_it") {
            return;
        }
        const THREADS: usize = 6;
        const LAUNCHES: usize = 40;
        let scope = dot_test_support::TempDir::new("launch-descriptors").unwrap();
        let descriptors = |name: String| {
            let list = scope.path().join(name);
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "exec ls /dev/fd >\"$1\"", "sh"])
                .arg(&list);
            let end = supervise_session(command, None, |_| Ok(()));
            assert!(
                matches!(end, Ok(SessionEnd::Exited(status)) if status.success()),
                "{end:?}"
            );
            std::fs::read_to_string(list).unwrap().lines().count()
        };
        let alone = descriptors("alone".into());
        let done = std::sync::atomic::AtomicBool::new(false);
        let more: Vec<usize> = std::thread::scope(|threads| {
            // Launches make such pairs too. More of them at the same time show
            // in seconds what a real update meets once in many days.
            for _ in 0..2 {
                threads.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        drop(internal_stream_pair().unwrap());
                        drop(internal_datagram_pair().unwrap());
                    }
                });
            }
            let launches: Vec<_> = (0..THREADS)
                .map(|thread| {
                    threads.spawn(move || {
                        (0..LAUNCHES)
                            .map(|launch| descriptors(format!("{thread}-{launch}")))
                            .filter(|count| *count != alone)
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let more = launches.into_iter().map(|thread| thread.join());
            let more: Vec<_> = more.collect();
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            more.into_iter().flat_map(|found| found.unwrap()).collect()
        });
        assert!(
            more.is_empty(),
            "{} of {} programs had other descriptors than the {alone} of one alone: {more:?}",
            more.len(),
            THREADS * LAUNCHES
        );
    }

    #[test]
    fn a_fork_pass_is_held_by_one_and_can_be_given_back_by_another_thread() {
        static GATE: ForkGate = ForkGate::new();
        let first = GATE.enter();
        let (sender, entered) = std::sync::mpsc::channel();
        std::thread::scope(|threads| {
            threads.spawn(move || {
                let _second = GATE.enter();
                sender.send(()).unwrap();
            });
            // It can only be seen not to have entered yet.
            let early = entered.recv_timeout(Duration::from_millis(50));
            assert!(early.is_err(), "two had the pass at once");
            threads.spawn(move || drop(first));
            entered.recv_timeout(Duration::from_secs(20)).unwrap();
        });
        // Who has a deadline does not wait beyond it, nor take what is not free.
        let pass = GATE.enter();
        let soon = Instant::now() + Duration::from_millis(20);
        assert!(GATE.enter_until(soon).is_none());
        drop(pass);
        assert!(GATE.enter_until(Instant::now()).is_some());
        // A panic with the pass does not lock the others out.
        let panicked = std::thread::spawn(|| {
            let _pass = GATE.enter();
            panic!("with the pass");
        });
        assert!(panicked.join().is_err());
        drop(GATE.enter());
    }

    /// A launch that fails gives the pass back, and one that is tried again has
    /// to give it back in between, or it waits for itself.
    ///
    /// Like the other tests of launches with [`ForkGate`], this can only fail
    /// where descriptors are marked late, so macOS decides.
    #[test]
    fn a_failed_launch_gives_the_fork_pass_back() {
        use std::os::unix::process::CommandExt as _;
        fn out_of_resources() -> Command {
            let mut command = Command::new("true");
            // SAFETY: the callback only returns an error.
            unsafe {
                command.pre_exec(|| Err(std::io::Error::from_raw_os_error(libc::EAGAIN)));
            }
            command
        }
        let _signals = Signals::install().unwrap();
        let (sender, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let launches = [
                command_failing_before_handshake as fn() -> Command,
                || Command::new("/unavailable/dot-launch-pass"),
                out_of_resources,
            ];
            for launch in launches {
                assert!(spawn_owned_session(launch()).is_err());
                assert!(spawn_owned_child(launch()).is_err());
            }
            sender.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(60))
            .expect("a failed launch hangs or did not fail");
        let limit = Instant::now() + Duration::from_secs(20);
        assert!(
            FORK_GATE.enter_until(limit).is_some(),
            "the pass was not given back"
        );
    }

    /// The pass is free as soon as the child exists. A program that starts
    /// slowly would hold up every other one otherwise.
    #[test]
    fn a_launch_gives_the_fork_pass_back_before_its_program_runs() {
        let _signals = Signals::install().unwrap();
        // The launch asks this before it lets the child run its program.
        let launch = spawn_owned_child_authorized(Command::new("true"), |_| {
            let limit = Instant::now() + Duration::from_secs(20);
            match FORK_GATE.enter_until(limit) {
                Some(_) => Ok(()),
                None => Err(std::io::Error::other("the pass is still taken")),
            }
        });
        match launch {
            Ok(OwnedLaunch::Live(child)) => drop(child),
            Ok(OwnedLaunch::Cancelled(signal)) => panic!("cancelled by {signal}"),
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn resolve_entry_stdio_mask_probes_live_without_capture() {
        let mask = resolve_entry_stdio_mask(0);
        assert_ne!(mask & ENTRY_STDIO_INITIALIZED, 0);
        for descriptor in 0..=2 {
            // SAFETY: fcntl with F_GETFD only observes descriptor validity.
            let open = unsafe { libc::fcntl(descriptor, libc::F_GETFD) } >= 0;
            assert_eq!(
                mask & (1 << descriptor) != 0,
                open,
                "descriptor {descriptor} must match the live probe"
            );
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
    fn entry_stdio_capture_runs_before_test_main() {
        // The test binary is a native binary, so one of the section
        // initializers must have captured the exec-boundary bitmap before
        // `main` (and before Rust's stdio sanitization). This guards the
        // linkage: it proves the capture objects survive into the binary
        // and run. It cannot prove which section each entry landed in
        // from in-process (on glibc the preinit entry sets the flag
        // first); musl placement is proven by the closed-stdio CLI tests
        // on the Alpine leg instead. If the linker drops the
        // initializers, musl falls back to a post-sanitization live
        // probe that mistakes closed descriptors for open ones.
        std::hint::black_box(&CAPTURE_ENTRY_STDIO);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        std::hint::black_box(&CAPTURE_ENTRY_STDIO_LATE);
        let mask = ENTRY_STDIO_MASK.load(std::sync::atomic::Ordering::Relaxed);
        assert_ne!(
            mask & ENTRY_STDIO_INITIALIZED,
            0,
            "exec-boundary stdio capture must run before main"
        );
    }
}
