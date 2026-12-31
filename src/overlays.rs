//! Overlay discovery and local-source validation.
//!
//! Owns filename-derived identities,
//! descriptor safety gates, single-descriptor parsing with the
//! strict/permissive split, physical-directory resolution, local
//! (`sync=none`) destination and inventory validation, the
//! configured/eligible/active lifecycle sets, and top-level
//! resolution across legacy and profile-aware discovery.
//!
//! Shell globals become
//! [`State`], environment-derived inputs arrive explicitly via
//! [`Inputs`], and stderr text (warnings, discovery errors) is
//! collected for engine callers to reproduce — the library never
//! prints. Exit codes mirror the shell: [`Error::code`] is 1 for a
//! filtered descriptor and 2 for usage errors and invalid
//! descriptors.
//!
//! Two deliberate shell quirks are replicated. Descriptor safety
//! shares the `od -An -t u1 | awk` repeat-marker fail-closed rule
//! documented on `profiles::file_safe`: any two consecutive
//! identical 16-byte chunks reject, exactly like the shell's
//! accidental strictness. Filename identity strips trailing
//! newlines, matching command-substitution capture.
//!
//! Forward compatibility: descriptors travel through the client
//! repository, which updates independently of the Dot release reading
//! them, so a well-formed key this release does not know must not fail
//! discovery (see [`crate::unknown_keys`]). A strict descriptor holding
//! one is still validated in full, then skipped: it never activates,
//! because the key could carry a restriction or trust rule (a host
//! filter, a pinned revision) whose absence would clone or link what the
//! newer Dot would not; a missing `url`/`path` is then no error either,
//! since the key may supply the source. A near miss of a known key still
//! fails as a typo.
//! Permissive (legacy, `sync=git`) parsing keeps warning about and
//! ignoring every unknown line, as it always has.
//!
//! One documented boundary: descriptor values cross from bytes to
//! `String` via lossy conversion (the `profiles` precedent), so a
//! non-UTF8 descriptor compares lossy where the shell compares raw
//! bytes. The shell suite carries no such fixtures; realistic
//! descriptors are UTF-8.

use std::collections::{HashMap, HashSet};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::unknown_keys::{DataKey, Effect};

/// Overlay failure, mirroring the shell exit codes and stderr
/// shapes. `Display` renders the exact stderr line the shell
/// prints on that path — empty means the shell prints nothing
/// and engine callers must not print either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Wrong arity or mode, silent (shell exit 2).
    Usage,
    /// Valid descriptor filtered from this host, silent (shell
    /// exit 1). Surfaces only from parsing; discovery consumes
    /// it.
    Filtered,
    /// Invalid descriptor: `  warning: {message}` (shell exit 2).
    Warning(String),
    /// Announced discovery error: `dot: overlay: {message}`
    /// unless suppressed under `DOT_OVERLAY_DISCOVERY_SILENT`
    /// (shell exit 2).
    Announced(String),
    /// Verbatim failure line (shell exit 1): the preflight
    /// warning, or a profiles-domain message whose
    /// `dot: profile: ` prefix the caller reproduces.
    Failed(String),
    /// Silent code-1 propagation: an unresolvable XDG base in
    /// the profiles-load step, which the shell propagates
    /// without printing.
    Unresolvable,
}

impl Error {
    /// Shell exit code for this failure.
    pub fn code(&self) -> i32 {
        match self {
            Error::Usage | Error::Warning(_) | Error::Announced(_) => 2,
            Error::Filtered | Error::Failed(_) | Error::Unresolvable => 1,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Usage | Error::Filtered | Error::Unresolvable => Ok(()),
            Error::Warning(message) => write!(formatter, "  warning: {message}"),
            Error::Announced(message) => write!(formatter, "dot: overlay: {message}"),
            Error::Failed(message) => write!(formatter, "{message}"),
        }
    }
}

/// What stopped discovery at one overlay's descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescriptorFault {
    /// The descriptor (or its file name) is malformed.
    Invalid,
    /// Two descriptors claim the overlay's name.
    Duplicate,
    /// A profile selects the overlay but no descriptor defines it.
    Missing,
}

impl DescriptorFault {
    /// A few words for a status row.
    pub fn summary(self) -> &'static str {
        match self {
            DescriptorFault::Invalid => "invalid descriptor",
            DescriptorFault::Duplicate => "duplicate descriptor",
            DescriptorFault::Missing => "no descriptor",
        }
    }
}

/// Every key a descriptor understands, in the order parsing matches them.
pub const DESCRIPTOR_KEYS: [&str; 6] = ["url", "path", "platforms", "hosts", "optional", "sync"];

/// Parse outcome for one descriptor: eligible with its
/// `name|path|url|conf|optional|sync` record, or filtered.
/// Invalid descriptors surface as [`Error::Warning`].
pub type ParseOutcome = Result<Option<String>, Error>;

/// Discovery state (the shell `OVERLAYS` / `CONFIGURED_*` /
/// `ELIGIBLE_*` / `ACTIVE_*` / `DOT_OVERLAY_*` /
/// `SELECTED_OVERLAY_NAMES` / `PHASE_ONE_*` globals).
#[derive(Debug, Clone, Default)]
pub struct State {
    /// `OVERLAYS`: the published record set.
    pub overlays: Vec<String>,
    /// `CONFIGURED_OVERLAY_NAMES`.
    pub configured: Vec<String>,
    /// `ELIGIBLE_OVERLAY_NAMES`.
    pub eligible_names: Vec<String>,
    /// `ELIGIBLE_OVERLAYS`.
    pub eligible: Vec<String>,
    /// `ACTIVE_OVERLAY_NAMES`.
    pub active_names: Vec<String>,
    /// `ACTIVE_OVERLAYS`.
    pub active: Vec<String>,
    /// `DOT_OVERLAY_LIFECYCLE` (`name|state|file`).
    pub lifecycle: Vec<String>,
    /// `SELECTED_OVERLAY_NAMES` (appended by legacy discovery;
    /// assigned verbatim from the inputs by [`discover`], like
    /// `_dot_profiles_load` keeps the shell array).
    pub selected: Vec<String>,
    /// `DOT_OVERLAY_DISCOVERY_ERROR`.
    pub discovery_error: Option<String>,
    /// The overlay whose descriptor stopped discovery, and how, when one
    /// did: the structured cause behind [`State::discovery_error`] for
    /// status rows.
    pub discovery_failed: Option<(String, DescriptorFault)>,
    /// Whether the discovery error is announced on stderr (false
    /// under `DOT_OVERLAY_DISCOVERY_SILENT=1`).
    pub discovery_announced: bool,
    /// Collected `  warning: ...` stderr lines, in order.
    pub warnings: Vec<String>,
    /// Keys selected strict descriptors hold that this release does not
    /// know; each names the overlay it kept from activating.
    pub unknown_keys: Vec<DataKey>,
    /// `PHASE_ONE_SELECTED_OVERLAY_NAMES`.
    pub phase_one_selected: Vec<String>,
    /// `PHASE_ONE_ELIGIBLE_OVERLAYS`.
    pub phase_one_eligible: Vec<String>,
    /// `PHASE_ONE_ACTIVE_OVERLAYS`.
    pub phase_one_active: Vec<String>,
}

/// Environment-derived discovery inputs. Strictness is forced
/// per branch by discovery itself (legacy permissive, selected
/// strict), never taken from the environment.
#[derive(Debug, Clone)]
pub struct Inputs {
    /// `$HOME` (tilde expansion, git-descriptor home paths).
    pub home: String,
    /// `$XDG_CONFIG_HOME` (empty means the default).
    pub xdg_config: String,
    /// `DOT_OVERLAY_DISCOVERY_SILENT=1`.
    pub discovery_silent: bool,
    /// `DOT_PROFILES_PRESENT=1`.
    pub profiles_present: bool,
    /// `SELECTED_OVERLAY_NAMES` (profile-aware discovery).
    pub selected: Vec<String>,
    /// Detected platform, or `None` when detection failed.
    pub platform: Option<String>,
    /// Termux dual `linux`+`android` identity.
    pub termux: bool,
    /// Detected short hostname, or `None` when detection failed.
    pub host: Option<String>,
    /// Current euid for ownership-gated checks.
    pub euid: u32,
}

/// `_overlay_name`: identity from a descriptor filename —
/// `10-work.conf` becomes `work`. `sync=none` also strips a
/// `.local` suffix, and a leading `NN-` run is removed.
pub fn overlay_name(file: &str, sync: &str) -> String {
    let base = file.rsplit('/').next().unwrap_or(file);
    let base = base.strip_suffix(".conf").unwrap_or(base);
    let base = if sync == "none" {
        base.strip_suffix(".local").unwrap_or(base)
    } else {
        base
    };
    strip_numeric_prefix(base).to_string()
}

/// `_overlay_profile_name`: profile-aware spelling — `.local` is
/// always normalized before the numeric prefix is removed.
pub fn overlay_profile_name(file: &str) -> String {
    let base = file.rsplit('/').next().unwrap_or(file);
    let base = base.strip_suffix(".conf").unwrap_or(base);
    let base = base.strip_suffix(".local").unwrap_or(base);
    strip_numeric_prefix(base).to_string()
}

/// Strip one leading `NN-` run (`^[0-9]+-(.+)$`, bash `=~`
/// semantics: `$` also anchors before a single trailing newline,
/// which stays out of the capture; anything else newline-shaped
/// fails the match and the base is kept whole, newlines included).
fn strip_numeric_prefix(base: &str) -> &str {
    match base.find('-') {
        Some(dash) if dash > 0 && base[..dash].bytes().all(|b| b.is_ascii_digit()) => {
            let rest = &base[dash + 1..];
            if rest.is_empty() {
                return base;
            }
            if let Some(stripped) = rest.strip_suffix('\n') {
                if stripped.is_empty() || stripped.contains('\n') {
                    return base;
                }
                return stripped;
            }
            if rest.contains('\n') {
                return base;
            }
            rest
        }
        _ => base,
    }
}

/// `_overlay_descriptor_value_safe`: the shared
/// `_dot_overlay_field_safe` gate — no pipe, C0 control, or DEL —
/// plus its `od` repeat-marker fail-closed quirk (see
/// [`descriptor_file_safe`]), since values travel through the same
/// `od -An -t u1 | awk` scan.
pub fn descriptor_value_safe(value: &[u8]) -> bool {
    crate::overlay_context::field_safe(value)
}

/// `_overlay_relative_path_safe`: a representable relative path —
/// non-empty, never absolute, with no empty, `.`, or `..` segments.
pub fn relative_path_safe(rel: &[u8]) -> bool {
    if !descriptor_value_safe(rel) || rel.is_empty() {
        return false;
    }
    let mut segments = rel.split(|byte| *byte == b'/');
    segments.all(|segment| !segment.is_empty() && segment != b"." && segment != b"..")
}

/// Mirror of the shell `od -An -t u1 | awk` descriptor-file scan:
/// regular non-symlink file, at most 65536 bytes, newline the only
/// accepted control byte, DEL rejected — and, like the shell,
/// fail-closed on `od`'s own `*` repeat marker for two consecutive
/// identical 16-byte chunks.
pub fn descriptor_file_safe(path: &Path) -> bool {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return false,
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return false;
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return false,
    };
    if bytes.len() > 65536 {
        return false;
    }
    if bytes
        .iter()
        .any(|byte| *byte != b'\n' && (*byte < 32 || *byte == 127))
    {
        return false;
    }
    let mut offset = 0;
    while offset + 32 <= bytes.len() {
        if bytes[offset..offset + 16] == bytes[offset + 16..offset + 32] {
            return false;
        }
        offset += 16;
    }
    true
}

/// `_overlay_conf_dir`: the `dot/overlays.d` configuration
/// directory. Resolution failure reads as an absent directory —
/// the shell's `[[ -d ... ]] || return 0` swallows it.
pub fn conf_dir(xdg_config: &str, home: &str) -> Option<String> {
    crate::xdg::path(crate::xdg::Kind::Config, "dot/overlays.d", xdg_config, home).ok()
}

/// Live matching inputs for one parse: detected platform (plus
/// the Termux dual identity) and short hostname. `None` on either
/// side means detection failed, which filters like the shell.
#[derive(Debug, Clone)]
pub struct MatchInputs {
    /// Detected platform.
    pub platform: Option<String>,
    /// Termux `PREFIX` dual identity.
    pub termux: bool,
    /// Detected short hostname.
    pub host: Option<String>,
}

/// `_parse_overlay_conf`: parse one descriptor into its
/// `name|path|url|conf|optional|sync` record. `Ok(Some)` is
/// eligible, `Ok(None)` is valid-but-filtered (exit 1), and
/// `Err(Error::Warning)` carries the `invalid overlay descriptor
/// ...` message (exit 2). Only non-fatal permissive warnings
/// accumulate in `warnings`; the fatal line travels in the error
/// so engine callers print it exactly once. A strict descriptor that
/// is valid and eligible except for keys this release does not know
/// reads as filtered and records them in `unknown_keys` (see the
/// module docs), so callers can tell it from a host or platform
/// filter. A link to nowhere reads as empty, matching the shell's
/// failed redirect.
pub fn parse_conf(
    file: &Path,
    file_text: &str,
    strict: bool,
    home: &str,
    matches: &MatchInputs,
    warnings: &mut Vec<String>,
    unknown_keys: &mut Vec<DataKey>,
) -> ParseOutcome {
    let invalid =
        |detail: &str| Error::Warning(format!("invalid overlay descriptor {file_text}: {detail}"));
    if strict && !descriptor_file_safe(file) {
        return Err(invalid("unsafe descriptor file"));
    }
    // One that nobody can read is no empty descriptor: that would deselect the
    // overlay. A link to nowhere is: an overlay that ships a descriptor may
    // drop it, and only a run that gets past it removes the link.
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if crate::overlay_sources::gone(&error) => Vec::new(),
        Err(error) => return Err(invalid(&error.to_string())),
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    let mut url = String::new();
    let mut path = String::new();
    let mut platforms = String::new();
    let mut hosts = String::new();
    let mut optional = String::new();
    let mut sync = "git".to_string();
    let mut seen = [0u32; 6];
    let mut strict_error: Option<String> = None;
    let mut unknown_lines: Vec<String> = Vec::new();
    // Well-formed keys from a newer Dot: (line, key), first line only.
    let mut newer_keys: Vec<(usize, String)> = Vec::new();
    // url, path, platforms, hosts, optional, sync: first key
    // whose prefix matches wins (the keys are pairwise
    // prefix-distinct, so order is irrelevant).
    for (index, line) in lines.into_iter().enumerate() {
        let number = index + 1;
        let slot = DESCRIPTOR_KEYS.iter().enumerate().find_map(|(index, key)| {
            line.strip_prefix(key)
                .and_then(|rest| rest.strip_prefix('='))
                .map(|value| (index, value))
        });
        match slot {
            Some((index, value)) => {
                if seen[index] > 0 && strict_error.is_none() {
                    strict_error = Some(format!("duplicate {}", DESCRIPTOR_KEYS[index]));
                }
                seen[index] += 1;
                match index {
                    0 => url = value.to_string(),
                    1 => path = value.to_string(),
                    2 => platforms = value.to_string(),
                    3 => hosts = value.to_string(),
                    4 => optional = value.to_string(),
                    _ => sync = value.to_string(),
                }
            }
            None => {
                if line.starts_with('#') || line.is_empty() {
                    continue;
                }
                unknown_lines.push(line.to_string());
                let key = line.split('=').next().unwrap_or(line);
                let well_formed = line.contains('=')
                    && !key.is_empty()
                    && key
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_');
                let typo = crate::unknown_keys::suggestion(key, &DESCRIPTOR_KEYS);
                if well_formed && typo.is_none() {
                    if !newer_keys.iter().any(|(_, seen)| seen == key) {
                        newer_keys.push((number, key.to_string()));
                    }
                } else if strict_error.is_none() {
                    // Malformed lines and near misses stay strict errors.
                    strict_error = Some(match typo {
                        Some(known) if well_formed => {
                            format!("unknown key: {key} (did you mean '{known}'?)")
                        }
                        _ => format!("unknown key: {key}"),
                    });
                }
            }
        }
    }
    if seen[5] > 1 {
        return Err(invalid("duplicate sync"));
    }
    if sync != "git" && sync != "none" {
        return Err(invalid(&format!("unknown sync value: {sync}")));
    }
    let name = overlay_name(file_text, &sync);
    if sync == "none" || seen[1] > 0 {
        if let Some(detail) = strict_error {
            return Err(invalid(&detail));
        }
        if sync != "none" {
            return Err(invalid("path requires sync=none"));
        }
        // A newer key may supply the source: the descriptor is skipped
        // below either way, so only the path checks are waived.
        let sourced = seen[1] == 1 && !path.is_empty();
        if !sourced && newer_keys.is_empty() {
            return Err(invalid("missing path"));
        }
        if seen[0] != 0 {
            return Err(invalid("url is not valid with sync=none"));
        }
        if seen[4] != 0 {
            return Err(invalid("optional is not valid with sync=none"));
        }
        if !descriptor_value_safe(name.as_bytes()) || !descriptor_value_safe(file_text.as_bytes()) {
            return Err(invalid("unrepresentable name or path"));
        }
        if sourced {
            if let Some(rest) = path.strip_prefix("~/") {
                path = format!("{home}/{rest}");
            } else if !path.starts_with('/') {
                return Err(invalid("path must be absolute or begin with ~/"));
            }
            if !descriptor_value_safe(path.as_bytes()) {
                return Err(invalid("unrepresentable path"));
            }
            if path == "/"
                || path.ends_with('/')
                || path.contains("//")
                || path.contains("/./")
                || path.ends_with("/.")
                || path.contains("/../")
                || path.ends_with("/..")
            {
                return Err(invalid("path must be normalized"));
            }
        }
        optional = "false".to_string();
    } else {
        if strict {
            if let Some(detail) = strict_error {
                return Err(invalid(&detail));
            }
        } else {
            for line in &unknown_lines {
                warnings.push(format!("  warning: unknown key in {file_text}: {line}"));
            }
        }
        if url.is_empty() {
            // A newer key may supply the source: the descriptor is skipped
            // below either way.
            if !strict {
                return Ok(None);
            }
            if newer_keys.is_empty() {
                return Err(invalid("missing url"));
            }
        }
        if !descriptor_value_safe(url.as_bytes()) {
            return Err(invalid("unrepresentable url"));
        }
        match optional.as_str() {
            "" | "true" | "false" => {}
            _ => {
                if strict {
                    return Err(invalid(&format!("unknown optional value: {optional}")));
                }
                warnings.push(format!(
                    "  warning: unknown optional value in {file_text}: {optional}"
                ));
            }
        }
    }
    if !platforms.is_empty() {
        let current = matches.platform.clone().unwrap_or_default();
        let matched = matches.platform.is_some()
            && crate::platform::platform_matches(Some(&platforms), &current, matches.termux)
                .unwrap_or(false);
        if !matched {
            return Ok(None);
        }
    }
    if !hosts.is_empty() {
        let current = matches.host.clone().unwrap_or_default();
        let matched = matches.host.is_some()
            && crate::platform::host_matches(Some(&hosts), &current).unwrap_or(false);
        if !matched {
            return Ok(None);
        }
    }
    // Strict parsing (always for `sync=none`) skips a descriptor holding
    // newer keys; permissive parsing warned about those lines above and
    // keeps ignoring them. Skip only after the known filters, so a host
    // the descriptor never applies to stays quiet: the key changes
    // nothing there.
    if (strict || sync == "none") && !newer_keys.is_empty() {
        return skip_newer(newer_keys, file_text, &name, unknown_keys);
    }
    if sync == "git" {
        path = format!("{home}/.dotfiles-{name}");
    }
    let optional = if optional.is_empty() {
        "false"
    } else {
        &optional
    };
    Ok(Some(format!(
        "{name}|{path}|{url}|{file_text}|{optional}|{sync}"
    )))
}

/// Record `newer` keys as what kept overlay `name` from activating; the
/// descriptor then reads as filtered (see [`parse_conf`]).
fn skip_newer(
    newer: Vec<(usize, String)>,
    file_text: &str,
    name: &str,
    unknown_keys: &mut Vec<DataKey>,
) -> ParseOutcome {
    for (line, key) in newer {
        crate::unknown_keys::record(
            unknown_keys,
            DataKey {
                path: file_text.to_string(),
                line,
                key,
                effect: Effect::OverlaySkipped(name.to_string()),
            },
        );
    }
    Ok(None)
}

/// Memoized answers for the two read-only overlay repository
/// probes below. A clean `dot update` re-probes each overlay ~8x
/// (progress totals, pull, link prep, link, normalize, discovery),
/// and each probe is a `git` subprocess plus supervisor round-trip;
/// strace on the 3-overlay fixture counts 26 `rev-parse
/// --show-toplevel` and 16 `config --get-all remote.origin.url`
/// spawns per update. The answers only change when the engine
/// itself mutates repository topology (overlay clone) or runs
/// arbitrary user code (extension hooks), so both call sites
/// invalidate explicitly and every other caller shares the run's
/// first answer. Shared across the pull-fleet scope threads via
/// the mutex; contention is negligible (tens of lookups per run).
///
/// `upstream` memoizes the raw stdout of `rev-parse --abbrev-ref
/// --symbolic-full-name @{u}` by command-prefix bytes: every pull
/// resolves it twice per repo (the upstream gate, then the fetch
/// preparation). Tracking names survive pulls (rebase and
/// fast-forward stay on the branch); only a fresh clone at the same
/// path, arbitrary hook code, or git passthrough can change them.
///
/// The epochs close the probe/invalidate race between threads: a
/// probe snapshots the epochs covering its answer before spawning
/// `git` and inserts only if none moved meanwhile. Otherwise one
/// thread could cache an answer observed before another thread's hook
/// replaced the repository, and later callers would trust it. Epochs
/// are scoped like the invalidations themselves (global, per path,
/// upstream), so invalidating one path never discards another path's
/// in-flight answer. Single-threaded callers never invalidate
/// mid-probe, so their behavior is unchanged.
#[derive(Default)]
struct WorktreeProbeCache {
    worktree: HashMap<Vec<u8>, bool>,
    origin: HashMap<(Vec<u8>, Vec<u8>), Result<String, String>>,
    upstream: HashMap<Vec<u8>, String>,
    /// Bumped by every whole-cache invalidation.
    generation: u64,
    /// Bumped whenever upstream answers are evicted.
    upstream_generation: u64,
    /// Per-path invalidation counts; absent means never invalidated.
    path_epochs: HashMap<Vec<u8>, u64>,
}

/// The epochs one cached answer depends on, captured before its probe.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ProbeEpoch {
    generation: u64,
    scoped: u64,
}

impl WorktreeProbeCache {
    fn path_epoch(&self, path: &[u8]) -> ProbeEpoch {
        ProbeEpoch {
            generation: self.generation,
            scoped: self.path_epochs.get(path).copied().unwrap_or(0),
        }
    }

    fn upstream_epoch(&self) -> ProbeEpoch {
        ProbeEpoch {
            generation: self.generation,
            scoped: self.upstream_generation,
        }
    }
}

static WORKTREE_PROBE_CACHE: OnceLock<Mutex<WorktreeProbeCache>> = OnceLock::new();

fn probe_cache() -> Option<std::sync::MutexGuard<'static, WorktreeProbeCache>> {
    WORKTREE_PROBE_CACHE
        .get_or_init(|| Mutex::new(WorktreeProbeCache::default()))
        .lock()
        .ok()
}

/// Run `insert` only if `epoch` still reads `started`, so an answer
/// probed before a concurrent invalidation is discarded. A `None`
/// start (poisoned cache) never inserts.
fn insert_if_current(
    started: Option<ProbeEpoch>,
    epoch: impl FnOnce(&WorktreeProbeCache) -> ProbeEpoch,
    insert: impl FnOnce(&mut WorktreeProbeCache),
) {
    let Some(started) = started else {
        return;
    };
    if let Some(mut cache) = probe_cache() {
        if epoch(&cache) == started {
            insert(&mut cache);
        }
    }
}

/// Drop every memoized probe answer. Extension hooks run arbitrary
/// user code that may replace repository directories, so the hook
/// boundary clears the cache after each execution.
pub(crate) fn invalidate_worktree_cache() {
    #[cfg(test)]
    let _gate = crate::memo::probe_cache_test_gate::shared();
    if let Some(mut cache) = probe_cache() {
        cache.worktree.clear();
        cache.origin.clear();
        cache.upstream.clear();
        // The generation bump already invalidates every in-flight probe,
        // so per-path epochs can reset without reopening the race.
        cache.path_epochs.clear();
        cache.generation = cache.generation.wrapping_add(1);
    }
}

/// Drop memoized probe answers for one overlay path. The staged
/// clone moves a fresh checkout into place, flipping both answers
/// for its destination from negative to positive.
pub(crate) fn invalidate_worktree_path(path: &Path) {
    let key = path.as_os_str().as_bytes().to_vec();
    if let Some(mut cache) = probe_cache() {
        // A probe of this path already in flight must not re-insert its
        // pre-clone answer.
        let epoch = cache.path_epochs.entry(key.clone()).or_insert(0);
        *epoch = epoch.wrapping_add(1);
        cache.upstream_generation = cache.upstream_generation.wrapping_add(1);
        cache.worktree.remove(&key);
        cache.origin.retain(|entry, _| entry.0 != key);
        // Upstream entries key by full command prefix, so evict any
        // entry addressing the replaced path. Over-eviction (one
        // path a prefix of another, or an empty key) only costs a
        // re-probe; `windows` would panic on a zero length.
        if key.is_empty() {
            cache.upstream.clear();
        } else {
            cache
                .upstream
                .retain(|entry, _| !entry.windows(key.len()).any(|w| w == key));
        }
    }
}

/// Drop every memoized upstream answer. Pulls keep tracking names
/// but a failed pull can leave a detached HEAD behind, so the pull
/// boundary clears unconditionally rather than trusting the tally.
pub(crate) fn invalidate_upstream_cache() {
    if let Some(mut cache) = probe_cache() {
        cache.upstream.clear();
        cache.upstream_generation = cache.upstream_generation.wrapping_add(1);
    }
}

/// Raw stdout of `rev-parse --abbrev-ref --symbolic-full-name @{u}`
/// under `prefix`, or `None` when git fails or exits nonzero.
/// Shared by the upstream gate, the fetch preparation, and the
/// dirty checks so each repo resolves its tracking name once per
/// run; the raw bytes (trailing newline included) let every
/// consumer trim exactly like its uncached probe did.
pub(crate) fn cached_upstream_raw(prefix: &[std::ffi::OsString]) -> Option<String> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut key = Vec::new();
    for arg in prefix {
        key.extend_from_slice(arg.as_os_str().as_bytes());
        key.push(0);
    }
    // Match the uncached path under cancellation: the supervised
    // spawn observes the latched signal and fails, which reads as
    // missing. Serving a stale hit here would let teardown proceed
    // as if uninterrupted.
    let cancelled = crate::cancellation::check().is_err();
    if cancelled {
        return None;
    }
    let started = match probe_cache() {
        Some(cache) => {
            if let Some(hit) = cache.upstream.get(&key) {
                return Some(hit.clone());
            }
            Some(cache.upstream_epoch())
        }
        None => None,
    };
    let output = crate::repos_base::run_git(
        prefix,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )?;
    if !output.status.success() {
        return None;
    }
    let answer = String::from_utf8_lossy(&output.stdout).into_owned();
    insert_if_current(started, WorktreeProbeCache::upstream_epoch, |cache| {
        cache.upstream.insert(key, answer.clone());
    });
    Some(answer)
}

/// `_overlay_is_worktree`: a directory whose `.git` entry exists
/// and whose physical directory is the `git` top level.
pub fn is_worktree(path: &Path) -> bool {
    if crate::cancellation::check().is_err() {
        return false;
    }
    let key = path.as_os_str().as_bytes().to_vec();
    if let Some(answer) = probe_cache().and_then(|cache| cache.worktree.get(&key).copied()) {
        return answer;
    }
    let started = probe_cache().map(|cache| cache.path_epoch(&key));
    let answer = is_worktree_uncached(path);
    // A failed spawn (missing `git`, fork pressure past the retry)
    // reports false but must not pin it: the next probe may run
    // with a working `git`. Only definitive subprocess answers
    // enter the cache.
    if let Some(determined) = answer {
        let epoch_key = key.clone();
        insert_if_current(
            started,
            |cache| cache.path_epoch(&epoch_key),
            |cache| {
                cache.worktree.insert(key, determined);
            },
        );
        return determined;
    }
    false
}

fn is_worktree_uncached(path: &Path) -> Option<bool> {
    if !path.is_dir() {
        return Some(false);
    }
    let dot_git = path.join(".git");
    if !(dot_git.is_dir() || dot_git.is_file()) {
        return Some(false);
    }
    let checkout = match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(_) => return Some(false),
    };
    let output = retry_once(|| {
        let mut command = crate::init_client_identity::host_git_command();
        command
            .arg("-C")
            .arg(path)
            .arg("rev-parse")
            .arg("--show-toplevel");
        crate::cleanup::run_session_output(
            command,
            None,
            crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
            crate::cleanup::LingerPolicy::Detach,
        )
    });
    let output = match output {
        Ok(output) => output,
        Err(_) => return None,
    };
    if !output.status.success() {
        return Some(false);
    }
    let top = String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string();
    match std::fs::canonicalize(&top) {
        Ok(canonical) => Some(canonical == checkout),
        Err(_) => Some(false),
    }
}

/// `_overlay_effective_url`: resolve local relative URLs from
/// `$HOME` before comparison, keeping scp/colon, scheme,
/// absolute, and Windows-drive spellings as configured.
pub fn effective_url(url: &str, home: &str) -> String {
    if url == "~" {
        return home.to_string();
    }
    if let Some(rest) = url.strip_prefix("~/") {
        return format!("{home}/{rest}");
    }
    if url.starts_with('/')
        || url.contains(':')
        || (url.len() >= 3
            && url.as_bytes()[0].is_ascii_alphabetic()
            && url.as_bytes()[1] == b':'
            && (url.as_bytes()[2] == b'/' || url.as_bytes()[2] == b'\\'))
    {
        return url.to_string();
    }
    format!("{home}/{url}")
}

/// Run one read-only git gate twice. A single retry absorbs transient
/// spawn pressure (fork bursts under parallel suites) without changing
/// any definitive answer: both attempts run the same read-only command,
/// and two failures return the second error.
pub(crate) fn retry_once<T, E>(mut attempt: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    match attempt() {
        Ok(value) => Ok(value),
        Err(_) => {
            std::thread::sleep(std::time::Duration::from_millis(1));
            attempt()
        }
    }
}

/// `_overlay_origin_matches`: the single authoritative origin URL
/// against the configured spelling. Returns the recorded URL on a
/// match, or the `<missing>` / `<multiple origin URLs>`
/// diagnostic the shell stores in `REPLY`.
pub fn origin_matches(path: &Path, expected: &str) -> Result<String, String> {
    if crate::cancellation::check().is_err() {
        return Err("<interrupted>".to_string());
    }
    let key = (
        path.as_os_str().as_bytes().to_vec(),
        expected.as_bytes().to_vec(),
    );
    if let Some(answer) = probe_cache().and_then(|cache| cache.origin.get(&key).cloned()) {
        return answer;
    }
    let started = probe_cache().map(|cache| cache.path_epoch(&key.0));
    let output = retry_once(|| {
        let mut command = crate::init_client_identity::host_git_command();
        command
            .arg("-C")
            .arg(path)
            .arg("config")
            .arg("--get-all")
            .arg("remote.origin.url");
        crate::cleanup::run_session_output(
            command,
            None,
            crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
            crate::cleanup::LingerPolicy::Detach,
        )
    });
    // A failed spawn reports `<missing>` (empty URL list) but must
    // not pin it; see `is_worktree`.
    let output = match output {
        Ok(output) => output,
        Err(_) => return Err("<missing>".to_string()),
    };
    let mut urls: Vec<String> = Vec::new();
    let text = String::from_utf8_lossy(&output.stdout);
    // Like `mapfile -t`: empty input reads zero lines, while a
    // blank line still reads one empty entry.
    if !text.is_empty() {
        let mut lines: Vec<&str> = text.split('\n').collect();
        if text.ends_with('\n') {
            lines.pop();
        }
        urls = lines.iter().map(|line| line.to_string()).collect();
    }
    let answer = match urls.len() {
        0 => Err("<missing>".to_string()),
        1 => {
            if urls[0] == expected {
                Ok(urls[0].clone())
            } else {
                Err(urls[0].clone())
            }
        }
        _ => Err("<multiple origin URLs>".to_string()),
    };
    let epoch_key = key.0.clone();
    insert_if_current(
        started,
        |cache| cache.path_epoch(&epoch_key),
        |cache| {
            cache.origin.insert(key, answer.clone());
        },
    );
    answer
}

/// `_overlay_checkout_matches` (from `repos/config.sh`, the small
/// overlay-scoped block discovery depends on): the worktree check
/// plus origin comparison. `Ok` carries the recorded URL;
/// `Err` carries the `REPLY` diagnostic.
pub fn checkout_matches(path: &Path, url: &str, home: &str) -> Result<String, String> {
    if !is_worktree(path) {
        return Err("<not a Git worktree>".to_string());
    }
    let expected = effective_url(url, home);
    origin_matches(path, &expected)
}

/// Most overlay checkouts whose probes run at the same time.
const PRIME_CHECKOUTS_AT_ONCE: usize = 8;

/// Fill the probe cache for the Git overlays among `records`, one thread
/// per overlay. Discovery asks each overlay two questions, one overlay
/// after the other, so their Git starts add up; asked side by side they
/// take as long as one overlay's. Only the cache changes: discovery still
/// asks every question itself, in its own order, and decides from the
/// answers. A single overlay has nothing to share a wait with.
fn prime_checkouts(records: &[String], home: &str) {
    let checkouts: Vec<(&str, &str)> = records
        .iter()
        .filter(|record| matches!(record_fields(record).2.as_str(), "" | "git"))
        .filter_map(|record| {
            let mut fields = record.split('|').skip(1);
            Some((fields.next()?, fields.next()?))
        })
        .collect();
    if checkouts.len() < 2 {
        return;
    }
    let host_git = crate::init_client_identity::carry_host_git();
    for group in checkouts.chunks(PRIME_CHECKOUTS_AT_ONCE) {
        std::thread::scope(|scope| {
            for (path, url) in group {
                let host_git = &host_git;
                // A thread that cannot start is only a missed optimization.
                let _ = std::thread::Builder::new()
                    .name("dot-prime".to_string())
                    .spawn_scoped(scope, move || {
                        let _host_git = host_git.bind();
                        let _ = checkout_matches(Path::new(path), url, home);
                    });
            }
        });
    }
}

/// The records discovery is about to probe, parsed ahead of its loop, in the
/// order of that loop. What this reports is dropped: the loop parses each
/// descriptor again and owns every warning, error, and skip. It ends where the
/// loop ends, at the first invalid descriptor, and leaves out a name that is
/// taken, so it asks nothing that the loop would not ask.
fn prime_descriptors<'a>(
    descriptors: impl Iterator<Item = &'a str>,
    profile_name: bool,
    inputs: &Inputs,
    matches: &MatchInputs,
) {
    let mut records = Vec::new();
    let mut names = HashSet::new();
    for file in descriptors {
        let mut unknown_keys = Vec::new();
        let parsed = parse_conf(
            Path::new(file),
            file,
            profile_name,
            &inputs.home,
            matches,
            &mut Vec::new(),
            &mut unknown_keys,
        );
        // A descriptor that this release cannot fully read claims its name too.
        if let Some(DataKey {
            effect: Effect::OverlaySkipped(name),
            ..
        }) = unknown_keys.first()
        {
            names.insert(name.clone());
        }
        match parsed {
            Ok(Some(record)) => {
                let name = record.split('|').next().unwrap_or("").to_string();
                if names.insert(name) {
                    records.push(record);
                }
            }
            Ok(None) | Err(Error::Filtered) => {}
            Err(_) => break,
        }
    }
    prime_checkouts(&records, &inputs.home);
}

/// `_overlay_physical_dir_candidate`: resolve the existing
/// ancestor physically, then append the still-missing suffix
/// lexically. Returns the `REPLY` value.
pub fn physical_dir_candidate(candidate: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt as _;
    let raw = candidate.as_os_str().as_bytes();
    if !raw.starts_with(b"/") {
        return None;
    }
    // A trailing slash leaves `${candidate##*/}` empty, which the
    // shell rejects once the path is not an existing directory.
    if raw.len() > 1 && raw.ends_with(b"/") && !candidate.is_dir() {
        return None;
    }
    let mut candidate = candidate.to_path_buf();
    let mut suffix = String::new();
    loop {
        if candidate.is_dir() {
            break;
        }
        if candidate == Path::new("/") {
            return None;
        }
        let part = candidate
            .file_name()
            .map(|name| name.as_bytes().to_vec())
            .unwrap_or_default();
        if part.is_empty() {
            return None;
        }
        suffix = format!("/{}{suffix}", String::from_utf8_lossy(&part));
        let parent = candidate
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        if parent.as_os_str().is_empty() {
            candidate = Path::new("/").to_path_buf();
        } else if parent == candidate {
            return None;
        } else {
            candidate = parent;
        }
    }
    let physical = std::fs::canonicalize(&candidate).ok()?;
    let physical = physical.to_string_lossy().into_owned();
    if physical == "/" {
        Some(format!("/{}", suffix.strip_prefix('/').unwrap_or(&suffix)))
    } else {
        Some(format!("{physical}{suffix}"))
    }
}

/// Whether a file opens for reading — the `[[ -r ... ]]` probe as
/// the kernel answers it (root included), without libc bindings.
fn readable_file(path: &Path) -> bool {
    path.is_file() && std::fs::File::open(path).is_ok()
}

/// Whether a directory lists and searches — the combined
/// `[[ -r ... && -x ... ]]` probe as the kernel answers it
/// (verified: listing alone accepts read-only directories, so the
/// search bit is probed by resolving `.` beneath).
fn searchable_dir(path: &Path) -> bool {
    path.is_dir() && std::fs::read_dir(path).is_ok() && std::fs::metadata(path.join(".")).is_ok()
}

/// `_overlay_local_destination_safe`: a relative inventory path
/// must resolve outside the overlay's own source tree.
/// `source_root_real` skips the `home` resolution when the caller
/// already canonicalized it. `Ok` clears `REPLY`; `Err` carries
/// the diagnostic.
pub fn local_destination_safe(
    path: &str,
    rel: &str,
    source_root_real: Option<&str>,
    home: &str,
) -> Result<(), String> {
    let overlay_home = format!("{path}/home");
    if !relative_path_safe(rel.as_bytes()) {
        return Err(format!(
            "{overlay_home} (unrepresentable destination: {rel})"
        ));
    }
    let source_root_real = match source_root_real {
        Some(root) => root.to_string(),
        None => match std::fs::canonicalize(&overlay_home) {
            Ok(canonical) => canonical.to_string_lossy().into_owned(),
            Err(_) => return Err(overlay_home),
        },
    };
    let source_prefix = if source_root_real == "/" {
        "/".to_string()
    } else {
        format!("{}/", source_root_real.trim_end_matches('/'))
    };
    let dst_parent = match rel.rfind('/') {
        Some(index) => format!("{home}/{}", &rel[..index]),
        None => home.to_string(),
    };
    let destination_real = match physical_dir_candidate(Path::new(&dst_parent)) {
        Some(resolved) => resolved,
        None => {
            return Err(format!(
                "{overlay_home} (cannot resolve destination: {rel})"
            ));
        }
    };
    let candidate_prefix = if destination_real == "/" {
        "/".to_string()
    } else {
        format!("{}/", destination_real.trim_end_matches('/'))
    };
    if candidate_prefix.starts_with(&source_prefix) {
        return Err(format!(
            "{overlay_home} (destination resolves inside source: {rel})"
        ));
    }
    Ok(())
}

/// Split an `OVERLAYS` record into `(name, path, sync)` with the
/// shell's `read` remainder rule (a surplus `|` stays in `sync`).
fn record_fields(record: &str) -> (String, String, String) {
    let mut fields = record.split('|');
    let name = fields.next().unwrap_or("").to_string();
    let path = fields.next().unwrap_or("").to_string();
    let _ = fields.next();
    let _ = fields.next();
    let _ = fields.next();
    let sync = fields.collect::<Vec<_>>().join("|");
    (name, path, sync)
}

/// `_overlay_destination_outside_local_sources`: no writer may
/// reach an active filesystem overlay's source through a symlinked
/// destination parent. Checks every `sync=none` record, not just
/// the writer's own source.
pub fn destination_outside_local_sources(
    rel: &str,
    overlays: &[String],
    home: &str,
) -> Result<(), String> {
    for entry in overlays {
        let (_, path, sync) = record_fields(entry);
        let sync = if sync.is_empty() { "git" } else { &sync };
        if sync != "none" {
            continue;
        }
        local_destination_safe(&path, rel, None, home)?;
    }
    Ok(())
}

/// `_overlay_local_source_entry_validate`: revalidate one
/// inventory entry by source path, relative path, and the
/// pre-resolved source root. `Err` carries the `REPLY`
/// diagnostic.
pub fn source_entry_validate(
    path: &str,
    src: &Path,
    rel: &str,
    source_root_real: &str,
    overlays: &[String],
    home: &str,
) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt as _;
    let overlay_home = format!("{path}/home");
    let expected = format!("{overlay_home}/{rel}");
    if src.as_os_str().as_bytes() != expected.as_bytes() || !relative_path_safe(rel.as_bytes()) {
        return Err(format!("{overlay_home} (unrepresentable entry)"));
    }
    let link = std::fs::symlink_metadata(src)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false);
    if link {
        let target = std::fs::metadata(src);
        let target = match target {
            Ok(target) => target,
            Err(_) => return Err(format!("{overlay_home} (dangling symlink: {rel})")),
        };
        if target.is_dir() {
            if !searchable_dir(src) {
                return Err(format!("{overlay_home} (unreadable symlink target: {rel})"));
            }
        } else if !target.is_file() || std::fs::File::open(src).is_err() {
            return Err(format!("{overlay_home} (unreadable symlink target: {rel})"));
        }
    } else if !readable_file(src) {
        return Err(format!("{overlay_home} (unreadable entry: {rel})"));
    }
    local_destination_safe(path, rel, Some(source_root_real), home)?;
    destination_outside_local_sources(rel, overlays, home)?;
    Ok(())
}

/// `_overlay_local_source_validate`: validate one filesystem
/// overlay's readable inventory. `Err` carries the `REPLY`
/// diagnostic. The shell stages `find -print0` output through a
/// scratch file; the walk here is in memory, which is
/// unobservable apart from speed.
pub fn source_validate(path: &str, overlays: &[String], home: &str) -> Result<(), String> {
    let overlay_home = format!("{path}/home");
    if !searchable_dir(Path::new(&overlay_home)) {
        return Err(overlay_home);
    }
    let source_root_real = match std::fs::canonicalize(&overlay_home) {
        Ok(canonical) => canonical.to_string_lossy().into_owned(),
        Err(_) => return Err(overlay_home),
    };
    let mut stack = vec![PathBuf::from(&overlay_home)];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => return Err(format!("could not read inventory for {overlay_home}")),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => return Err(format!("could not read inventory for {overlay_home}")),
            };
            let src = entry.path();
            let rel = match src
                .to_string_lossy()
                .strip_prefix(&format!("{overlay_home}/"))
            {
                Some(rel) => rel.to_string(),
                None => {
                    return Err(format!("{overlay_home} (unrepresentable entry)"));
                }
            };
            // A file vanishing mid-walk fails its entry check
            // below, exactly like the shell's `find`-then-stat
            // sequence — only traversal failures are inventory
            // errors.
            let kind = std::fs::symlink_metadata(&src).map(|meta| meta.file_type());
            let kind = match kind {
                Ok(kind) => kind,
                Err(_) => {
                    source_entry_validate(path, &src, &rel, &source_root_real, overlays, home)?;
                    continue;
                }
            };
            if kind.is_symlink() || kind.is_file() {
                // `*.~[0-9]*~` editor backups never ship: a
                // `.~` run whose next byte is a digit, with a
                // trailing `~`.
                if let Some(base) = rel.rsplit('/').next() {
                    if base.ends_with('~')
                        && base.as_bytes().windows(3).any(|window| {
                            window[0] == b'.' && window[1] == b'~' && window[2].is_ascii_digit()
                        })
                    {
                        continue;
                    }
                }
                source_entry_validate(path, &src, &rel, &source_root_real, overlays, home)?;
            } else if kind.is_dir() {
                stack.push(src);
            }
        }
    }
    Ok(())
}

/// `_preflight_local_overlays`: validate every active filesystem
/// overlay. `Err` carries the full
/// `  warning: {name} overlay source is unavailable: ...` line.
pub fn preflight(state: &mut State, home: &str) -> Result<(), String> {
    for entry in state.overlays.clone() {
        let (name, path, sync) = record_fields(&entry);
        if sync.is_empty() || sync == "git" {
            continue;
        }
        if sync != "none" {
            continue;
        }
        if let Err(diagnostic) = source_validate(&path, &state.overlays, home) {
            let warning = format!("  warning: {name} overlay source is unavailable: {diagnostic}");
            state.warnings.push(warning.clone());
            return Err(warning);
        }
    }
    Ok(())
}

/// `_overlay_record_active_existing`: a usable source without
/// network access or mutation.
pub fn record_active_existing(record: &str, home: &str) -> bool {
    let (_, _path, sync) = record_fields(record);
    if sync.is_empty() || sync == "git" {
        let mut fields = record.split('|');
        let _ = fields.next();
        let path = fields.next().unwrap_or("").to_string();
        let url = fields.next().unwrap_or("").to_string();
        return checkout_matches(Path::new(&path), &url, home).is_ok();
    }
    if sync == "none" {
        let mut fields = record.split('|');
        let _ = fields.next();
        let path = fields.next().unwrap_or("").to_string();
        return source_validate(&path, &[], home).is_ok();
    }
    false
}

/// `_dot_overlay_use_set`: publish exactly one set as `OVERLAYS`.
pub fn use_set(state: &mut State, kind: &str) -> Result<(), Error> {
    match kind {
        "eligible" => state.overlays = state.eligible.clone(),
        "active" => state.overlays = state.active.clone(),
        _ => return Err(Error::Usage),
    }
    Ok(())
}

/// Sorted `*.conf` descriptor files, like the shell glob. A directory that
/// is there but cannot be listed is an error: no descriptors would mean that
/// every overlay was deselected, and the update would remove all links.
fn descriptor_files(conf_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(conf_dir)? {
        let path = entry?.path();
        // Shell `*.conf` glob semantics, byte-exact: the basename must end in
        // `.conf`, and glob `*` never matches a leading dot (so `.conf` and
        // `.x.conf` are skipped even though the suffix matches).
        let named = path.file_name().is_some_and(|base| {
            let base = base.as_bytes();
            !base.starts_with(b".") && base.ends_with(b".conf")
        });
        if !named {
            continue;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() || meta.file_type().is_file() => {
                files.push(path);
            }
            Ok(_) => {}
            Err(error) if crate::overlay_sources::gone(&error) => {}
            Err(error) => return Err(error),
        }
    }
    files.sort();
    Ok(files)
}

/// Whether there is no descriptor directory. One that cannot be looked at,
/// or a link to one that is gone, is not absent: [`discover`] reports it.
pub fn descriptors_absent(conf_dir: &Path) -> bool {
    match std::fs::metadata(conf_dir) {
        Ok(meta) => !meta.is_dir(),
        Err(error) => {
            crate::overlay_sources::gone(&error) && std::fs::symlink_metadata(conf_dir).is_err()
        }
    }
}

/// The discovery error for a descriptor directory that cannot be listed.
fn unlisted_descriptors(
    state: &mut State,
    silent: bool,
    conf_dir: &Path,
    error: &std::io::Error,
) -> Result<(), Error> {
    let message = format!(
        "cannot read overlay descriptors: {}: {error}",
        conf_dir.display()
    );
    state.discovery_error = Some(message.clone());
    state.discovery_announced = !silent;
    Err(Error::Announced(message))
}

/// Whether a descriptor path passes the `[[ -f || -L ]]` gate.
fn descriptor_present(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink() || meta.is_file(),
        Err(_) => false,
    }
}

/// Lifecycle state for one selected descriptor that parsed but
/// has no usable source.
fn unavailable_state(record: &str) -> &str {
    let optional = record.split('|').nth(4).unwrap_or("");
    if optional == "true" {
        "selected-optional-unavailable"
    } else {
        "selected-unavailable"
    }
}

/// `_discover_overlays`: reset and rediscover from the
/// configuration directory. A missing directory is a clean pass;
/// profile-aware discovery additionally needs the selected names
/// from the profiles state.
pub fn discover(
    state: &mut State,
    conf_dir: &Path,
    conf_text: &str,
    inputs: &Inputs,
    matches: &MatchInputs,
) -> Result<(), Error> {
    *state = State::default();
    if descriptors_absent(conf_dir) {
        return Ok(());
    }
    if !inputs.profiles_present {
        return discover_legacy(state, conf_dir, conf_text, inputs, matches);
    }
    // The selection echoes back verbatim on every path, including
    // the error returns below (the shell threads
    // `SELECTED_OVERLAY_NAMES` through untouched).
    state.selected = inputs.selected.clone();
    let mut descriptors: HashMap<String, String> = HashMap::new();
    let files = match descriptor_files(conf_dir) {
        Ok(files) => files,
        Err(error) => {
            return unlisted_descriptors(state, inputs.discovery_silent, conf_dir, &error);
        }
    };
    for file in files {
        if !descriptor_present(&file) {
            continue;
        }
        let text = file.to_string_lossy().into_owned();
        let name = overlay_profile_name(&text);
        if !crate::profiles::identifier_valid(name.as_bytes()) {
            let base = file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            return discover_error(
                state,
                inputs.discovery_silent,
                (&name, DescriptorFault::Invalid),
                format!("invalid overlay descriptor filename: {base}"),
            );
        }
        if let Some(first) = descriptors.get(&name) {
            return discover_error(
                state,
                inputs.discovery_silent,
                (&name, DescriptorFault::Duplicate),
                format!("duplicate overlay name '{name}' in {first} and {text}"),
            );
        }
        descriptors.insert(name.clone(), text);
        state.configured.push(name);
    }
    let selected: HashSet<String> = inputs.selected.iter().cloned().collect();
    for name in &inputs.selected {
        if !descriptors.contains_key(name) {
            return discover_error(
                state,
                inputs.discovery_silent,
                (name, DescriptorFault::Missing),
                format!("selected overlay has no descriptor: {name}"),
            );
        }
    }
    prime_descriptors(
        state
            .configured
            .iter()
            .filter(|name| selected.contains(*name))
            .map(|name| descriptors[name].as_str()),
        true,
        inputs,
        matches,
    );
    for name in state.configured.clone() {
        let file = descriptors[&name].clone();
        if !selected.contains(&name) {
            state.lifecycle.push(format!("{name}|not-selected|{file}"));
            continue;
        }
        let mut unknown_keys = Vec::new();
        let parsed = parse_conf(
            Path::new(&file),
            &file,
            true,
            &inputs.home,
            matches,
            &mut state.warnings,
            &mut unknown_keys,
        );
        // A descriptor this release cannot fully read is selected but
        // never eligible; its own lifecycle state keeps it apart from a
        // host or platform filter. Its keys use the profile-aware name
        // (`20-beta.local.conf` is `beta` here even with `sync=git`).
        let unsupported = !unknown_keys.is_empty();
        for key in &mut unknown_keys {
            key.effect = Effect::OverlaySkipped(name.clone());
        }
        state.unknown_keys.extend(unknown_keys);
        match parsed {
            Ok(Some(record)) => {
                state.eligible_names.push(name.clone());
                state.eligible.push(record.clone());
                if record_active_existing(&record, &inputs.home) {
                    state.active_names.push(name.clone());
                    state.active.push(record);
                    state.lifecycle.push(format!("{name}|active|{file}"));
                } else {
                    let lifecycle = unavailable_state(&record);
                    state.lifecycle.push(format!("{name}|{lifecycle}|{file}"));
                }
            }
            Ok(None) if unsupported => {
                state
                    .lifecycle
                    .push(format!("{name}|selected-unsupported|{file}"));
            }
            Ok(None) => {
                state
                    .lifecycle
                    .push(format!("{name}|selected-ineligible|{file}"));
            }
            Err(error) => {
                // Like the legacy loop: the warning text becomes
                // the discovery error while the status passes
                // through unchanged — a warning stays a
                // `  warning:` line, never a `dot: overlay:`
                // announcement (so `discovery_announced` stays
                // false); a filter lands in the lifecycle.
                let message = match error {
                    Error::Warning(message) => message,
                    Error::Filtered => {
                        state
                            .lifecycle
                            .push(format!("{name}|selected-ineligible|{file}"));
                        continue;
                    }
                    other => return Err(other),
                };
                state.eligible.clear();
                state.active.clear();
                state.discovery_failed = Some((name.clone(), DescriptorFault::Invalid));
                state.discovery_error = Some(if message.is_empty() {
                    format!("invalid selected overlay descriptor: {file}")
                } else {
                    message.clone()
                });
                return Err(Error::Warning(message));
            }
        }
    }
    use_set(state, "eligible")
}

/// Record a discovery error: set `DOT_OVERLAY_DISCOVERY_ERROR`
/// and announce unless silent. Always fails like the shell.
fn discover_error(
    state: &mut State,
    silent: bool,
    (name, fault): (&str, DescriptorFault),
    message: String,
) -> Result<(), Error> {
    state.discovery_error = Some(message);
    state.discovery_failed = Some((name.to_string(), fault));
    state.discovery_announced = !silent;
    Err(Error::Announced(
        state.discovery_error.clone().unwrap_or_default(),
    ))
}

/// Legacy discovery (profiles absent): every descriptor is
/// implicitly selected, duplicates warn and skip.
fn discover_legacy(
    state: &mut State,
    conf_dir: &Path,
    conf_text: &str,
    inputs: &Inputs,
    matches: &MatchInputs,
) -> Result<(), Error> {
    let _ = conf_text;
    let mut seen: HashSet<String> = HashSet::new();
    let files = match descriptor_files(conf_dir) {
        Ok(files) => files,
        Err(error) => {
            return unlisted_descriptors(state, inputs.discovery_silent, conf_dir, &error);
        }
    };
    let files: Vec<PathBuf> = files
        .into_iter()
        .filter(|file| descriptor_present(file))
        .collect();
    prime_descriptors(
        files.iter().filter_map(|file| file.to_str()),
        false,
        inputs,
        matches,
    );
    for file in files {
        let text = file.to_string_lossy().into_owned();
        let mut unknown_keys = Vec::new();
        let parsed = parse_conf(
            Path::new(&file),
            &text,
            false,
            &inputs.home,
            matches,
            &mut state.warnings,
            &mut unknown_keys,
        );
        // Only `sync=none` descriptors parse strictly here; one this
        // release cannot fully read gets a lifecycle record (filtered
        // descriptors otherwise get none) so doctor can name it.
        if let Some(DataKey {
            effect: Effect::OverlaySkipped(name),
            ..
        }) = unknown_keys.first()
        {
            state
                .lifecycle
                .push(format!("{name}|selected-unsupported|{text}"));
            // It still claims its name: a later same-named descriptor
            // must not take over its place on this release only.
            seen.insert(name.clone());
        }
        state.unknown_keys.extend(unknown_keys);
        match parsed {
            Ok(Some(record)) => {
                let name = record.split('|').next().unwrap_or("").to_string();
                if !seen.insert(name.clone()) {
                    state.warnings.push(format!(
                        "  warning: duplicate overlay name '{name}' in {text} — skipping"
                    ));
                    continue;
                }
                state.configured.push(name.clone());
                state.selected.push(name.clone());
                state.eligible_names.push(name.clone());
                state.eligible.push(record.clone());
                if record_active_existing(&record, &inputs.home) {
                    state.active_names.push(name.clone());
                    state.active.push(record);
                    state.lifecycle.push(format!("{name}|active|{text}"));
                } else {
                    let lifecycle = unavailable_state(&record);
                    state.lifecycle.push(format!("{name}|{lifecycle}|{text}"));
                }
            }
            Ok(None) => {}
            Err(error) => {
                // The shell records the warning text as the
                // discovery error and returns the parse status
                // unchanged: a warning stays a `  warning:` line
                // (never a `dot: overlay:` announcement), a filter
                // skips, anything else propagates as-is.
                let message = match error {
                    Error::Warning(message) => message,
                    Error::Filtered => continue,
                    other => return Err(other),
                };
                state.discovery_failed =
                    Some((overlay_profile_name(&text), DescriptorFault::Invalid));
                state.discovery_error = Some(if message.is_empty() {
                    format!("invalid overlay descriptor: {text}")
                } else {
                    message.clone()
                });
                state.eligible.clear();
                state.active.clear();
                return Err(Error::Warning(message));
            }
        }
    }
    use_set(state, "eligible")
}

/// Environment-derived resolution inputs for [`resolve`].
#[derive(Debug, Clone)]
pub struct ResolveInputs {
    /// `$HOME` (tilde expansion, git-descriptor home paths).
    pub home: String,
    /// `$XDG_CONFIG_HOME` (empty means the default).
    pub xdg_config: String,
    /// `DOT_OVERLAY_DISCOVERY_SILENT=1`.
    pub discovery_silent: bool,
    /// `DOT_DEFAULT_PROFILE` (`None` means unset, defaulting to
    /// `base` at load time).
    pub default_profile: Option<String>,
    /// Login name for selector resolution (`None` reproduces a
    /// failed `id -un` determination).
    pub user: Option<String>,
    /// Short hostname for selector resolution and descriptor
    /// matching (`None` filters gated descriptors and reproduces a
    /// failed hostname determination).
    pub host: Option<String>,
    /// Detected platform for descriptor matching (`None` filters,
    /// like failed detection on the shell side).
    pub platform: Option<String>,
    /// Termux dual `linux`+`android` identity for matching.
    pub termux: bool,
    /// Current euid for ownership-gated checks.
    pub euid: u32,
}

/// Every key a resolution's profile, selector, and selected descriptor
/// files hold that this release does not know, in reading order.
pub fn unknown_keys<'a>(
    state: &'a State,
    profiles: &'a crate::profiles::State,
) -> impl Iterator<Item = &'a DataKey> {
    profiles.unknown_keys.iter().chain(&state.unknown_keys)
}

/// `_dot_resolve_overlays`: top-level overlay resolution across
/// legacy and profile-aware discovery. `mode` is one of
/// `converge`, `inspect`, or `fetch` — empty takes the shell
/// `${1:-inspect}` default; anything else is [`Error::Usage`]
/// (silent, exit 2).
///
/// Legacy clients (no `profiles.d`) discover once, then publish
/// the eligible set under converge but the active set otherwise.
/// Profile clients select `base`, discover, snapshot the phase-one
/// sets, publish `active`, resolve selectors from the active
/// personal directories, rediscover with the final selection, and
/// publish eligible under converge but active otherwise. The
/// second discovery resets the published sets like the shell, so
/// the phase-one snapshot is carried across it — on the shell
/// side those variables live outside the rediscovered globals.
/// Profile failures surface as [`Error::Failed`] carrying the full
/// `dot: profile: ...` line (exit 1); an unresolvable profiles
/// base stays silent as [`Error::Unresolvable`] (exit 1), like the
/// shell's `dot_xdg_path ... || return` propagation.
pub fn resolve(
    state: &mut State,
    profiles: &mut crate::profiles::State,
    mode: &str,
    inputs: &ResolveInputs,
) -> Result<(), Error> {
    let mode = if mode.is_empty() { "inspect" } else { mode };
    match mode {
        "converge" | "inspect" | "fetch" => (),
        _ => return Err(Error::Usage),
    }
    let profiles_dir = match crate::xdg::path(
        crate::xdg::Kind::Config,
        "dot/profiles.d",
        &inputs.xdg_config,
        &inputs.home,
    ) {
        Ok(dir) => dir,
        Err(crate::xdg::Error::Unresolvable) => return Err(Error::Unresolvable),
        Err(crate::xdg::Error::Usage) => return Err(Error::Usage),
    };
    profiles
        .load(
            Some(Path::new(&profiles_dir)),
            &inputs.xdg_config,
            &inputs.home,
            inputs.default_profile.as_deref(),
        )
        .map_err(|error| Error::Failed(format!("dot: profile: {}", error.message)))?;
    let matches = MatchInputs {
        platform: inputs.platform.clone(),
        termux: inputs.termux,
        host: inputs.host.clone(),
    };
    let mut discover_inputs = Inputs {
        home: inputs.home.clone(),
        xdg_config: inputs.xdg_config.clone(),
        discovery_silent: inputs.discovery_silent,
        profiles_present: profiles.present,
        selected: profiles.overlay_names.clone(),
        platform: inputs.platform.clone(),
        termux: inputs.termux,
        host: inputs.host.clone(),
        euid: inputs.euid,
    };
    let conf = conf_dir(&inputs.xdg_config, &inputs.home);
    // A missing base reads as an absent directory, which discovery
    // passes cleanly like the shell's `[[ -d ... ]] || return 0`.
    let (conf_path, conf_text) = match &conf {
        Some(dir) => (PathBuf::from(dir), dir.clone()),
        None => (PathBuf::new(), String::new()),
    };
    if !profiles.present {
        discover(state, &conf_path, &conf_text, &discover_inputs, &matches)?;
        // Legacy discovery appends every name to the shared
        // `SELECTED_OVERLAY_NAMES` global, which the profiles load
        // above cleared — mirror that publication on the profiles
        // side, where the global is declared.
        profiles.overlay_names = state.selected.clone();
        if mode != "converge" {
            use_set(state, "active")?;
        }
        return Ok(());
    }
    profiles
        .select_base()
        .map_err(|error| Error::Failed(format!("dot: profile: {}", error.message)))?;
    discover_inputs.selected = profiles.overlay_names.clone();
    discover(state, &conf_path, &conf_text, &discover_inputs, &matches)?;
    state.phase_one_selected = profiles.overlay_names.clone();
    state.phase_one_eligible = state.eligible.clone();
    state.phase_one_active = state.active.clone();
    use_set(state, "active")?;
    let user = match &inputs.user {
        Some(user) => user.clone(),
        None => {
            return Err(Error::Failed(
                "dot: profile: cannot determine current user".to_string(),
            ));
        }
    };
    let host = match &inputs.host {
        Some(host) => host.clone(),
        None => {
            return Err(Error::Failed(
                "dot: profile: cannot determine current short hostname".to_string(),
            ));
        }
    };
    let active: Vec<&str> = state.active.iter().map(String::as_str).collect();
    profiles
        .resolve_default(
            &inputs.xdg_config,
            &inputs.home,
            &active,
            &state.unknown_keys,
            &user,
            &host,
            inputs.euid,
        )
        .map_err(|error| Error::Failed(format!("dot: profile: {}", error.message)))?;
    discover_inputs.selected = profiles.overlay_names.clone();
    let phase_one_selected = state.phase_one_selected.clone();
    let phase_one_eligible = state.phase_one_eligible.clone();
    let phase_one_active = state.phase_one_active.clone();
    // Phase-one keys need no carrying: a skipped `base` overlay makes the
    // selection fall back to `base`, so the final pass reads it again.
    discover(state, &conf_path, &conf_text, &discover_inputs, &matches)?;
    state.phase_one_selected = phase_one_selected;
    state.phase_one_eligible = phase_one_eligible;
    state.phase_one_active = phase_one_active;
    if mode == "converge" {
        use_set(state, "eligible")?;
    } else {
        use_set(state, "active")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_once_passes_first_success_through() {
        let mut calls = 0;
        let result: Result<&str, &str> = retry_once(|| {
            calls += 1;
            Ok("ok")
        });
        assert_eq!(result, Ok("ok"));
        assert_eq!(calls, 1);
    }

    #[test]
    fn retry_once_recovers_transient_failure() {
        let mut calls = 0;
        let result: Result<&str, &str> = retry_once(|| {
            calls += 1;
            if calls == 1 {
                Err("transient")
            } else {
                Ok("recovered")
            }
        });
        assert_eq!(result, Ok("recovered"));
        assert_eq!(calls, 2);
    }

    #[test]
    fn retry_once_returns_second_error_after_two_failures() {
        let mut calls = 0;
        let result: Result<&str, &str> = retry_once(|| {
            calls += 1;
            Err("down")
        });
        assert_eq!(result, Err("down"));
        assert_eq!(calls, 2);
    }

    /// A fake `git` that logs every invocation and emulates the two
    /// read-only probes, so repeated probes assert exact spawn counts
    /// without wall-clock gates.
    struct CountingGit {
        _scope: dot_test_support::TempDir,
        log: std::path::PathBuf,
        shim: std::path::PathBuf,
    }

    impl CountingGit {
        fn new(tag: &str, url: &str) -> Self {
            Self::with_body(
                tag,
                &format!(
                    "if [ \"$3\" = rev-parse ]; then printf '%s\\n' \"$2\"; else printf '%s\\n' \"{url}\"; fi\n",
                ),
            )
        }

        fn failing(tag: &str) -> Self {
            Self::with_body(tag, "exit 1\n")
        }

        fn with_body(tag: &str, body: &str) -> Self {
            let scope = dot_test_support::TempDir::new_exec(&format!("overlay-counting-git-{tag}"))
                .expect("counting git scope");
            let log = scope.path().join("invocations.log");
            let shim = scope.path().join("git");
            // `$1` is `-C`, `$2` the directory, `$3` the subcommand.
            // `--show-toplevel` echoes the directory back (the caller
            // canonicalizes both sides, so any spelling round-trips);
            // `config --get-all` reports one canned URL line. The
            // failing variant exits nonzero with empty output, like
            // git refusing a broken repository.
            // The readiness probe exits before logging, so counts stay
            // exact; see `dot_test_support::publish_fixture_script`.
            dot_test_support::publish_fixture_script(
                &shim,
                &format!(
                    "printf '%s\\n' \"$*\" >> {log}\n{body}",
                    log = log.display(),
                ),
            )
            .expect("counting git shim");
            Self {
                _scope: scope,
                log,
                shim,
            }
        }

        fn invocations(&self) -> usize {
            let text = std::fs::read_to_string(&self.log).unwrap_or_default();
            if text.is_empty() {
                0
            } else {
                text.lines().count()
            }
        }
    }

    #[test]
    fn repeated_worktree_probes_spawn_git_once_per_distinct_query() {
        let _cache_still = crate::memo::probe_cache_test_gate::exclusive();
        let git = CountingGit::new("dedup", "https://example/repo.git");
        let repo = git._scope.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).expect("fixture git dir");
        crate::init_client_identity::with_host_git(git.shim.as_path(), || {
            assert!(is_worktree(&repo));
            assert!(is_worktree(&repo));
            assert!(origin_matches(&repo, "https://example/repo.git").is_ok());
            assert!(origin_matches(&repo, "https://example/repo.git").is_ok());
            assert!(origin_matches(&repo, "https://example/other.git").is_err());
        });
        assert_eq!(git.invocations(), 3);
    }

    #[test]
    fn worktree_probe_cache_clears_per_path_and_globally() {
        let _cache_still = crate::memo::probe_cache_test_gate::exclusive();
        let git = CountingGit::new("invalidate", "https://example/repo.git");
        let repo = git._scope.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).expect("fixture git dir");
        crate::init_client_identity::with_host_git(git.shim.as_path(), || {
            assert!(is_worktree(&repo));
            assert!(is_worktree(&repo));
            assert_eq!(git.invocations(), 1);
            invalidate_worktree_path(&repo);
            assert!(is_worktree(&repo));
            assert_eq!(git.invocations(), 2);
            assert!(origin_matches(&repo, "https://example/repo.git").is_ok());
            assert!(origin_matches(&repo, "https://example/repo.git").is_ok());
            assert_eq!(git.invocations(), 3);
            invalidate_worktree_cache();
            assert!(is_worktree(&repo));
            assert!(origin_matches(&repo, "https://example/repo.git").is_ok());
            assert_eq!(git.invocations(), 5);
        });
    }

    /// A counting git shim that blocks every call until `release`
    /// exists, so a test can invalidate while the probe is in flight.
    /// Returns the gate's scope, which must outlive the shim's use.
    fn gated_git(tag: &str) -> (CountingGit, PathBuf, dot_test_support::TempDir) {
        let gate =
            dot_test_support::TempDir::new(&format!("overlay-gate-{tag}")).expect("gate scope");
        let release = gate.path().join("release");
        let git = CountingGit::with_body(
            tag,
            &format!(
                "while [ ! -e '{release}' ]; do sleep 0.01; done\nif [ \"$3\" = rev-parse ]; then printf '%s\\n' \"$2\"; else printf '%s\\n' https://example/repo.git; fi\n",
                release = release.display(),
            ),
        );
        (git, release, gate)
    }

    fn wait_for_invocations(git: &CountingGit, count: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while git.invocations() < count {
            assert!(
                std::time::Instant::now() < deadline,
                "probe never reached git ({} invocations)",
                git.invocations()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn invalidation_during_a_probe_discards_its_answer() {
        let _cache_still = crate::memo::probe_cache_test_gate::exclusive();
        let (git, release, _gate) = gated_git("mid-probe");
        let repo = git._scope.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).expect("fixture git dir");
        let shim = git.shim.clone();
        std::thread::scope(|scope| {
            let probe = scope.spawn(|| {
                crate::init_client_identity::with_host_git(shim.as_path(), || {
                    (
                        is_worktree(&repo),
                        origin_matches(&repo, "https://example/repo.git"),
                    )
                })
            });
            // The worktree probe is now blocked inside git: invalidate the
            // path underneath it, then let it (and the origin probe) finish.
            wait_for_invocations(&git, 1);
            invalidate_worktree_path(&repo);
            std::fs::write(&release, b"").expect("release gate");
            let (worktree, origin) = probe.join().expect("probe thread");
            assert!(worktree);
            assert!(origin.is_ok());
        });
        assert_eq!(git.invocations(), 2);
        crate::init_client_identity::with_host_git(git.shim.as_path(), || {
            // The stale worktree answer was discarded and re-probes; the
            // origin probe started after the invalidation and stays cached.
            assert!(is_worktree(&repo));
            assert!(origin_matches(&repo, "https://example/repo.git").is_ok());
        });
        assert_eq!(git.invocations(), 3);
    }

    #[test]
    fn invalidating_one_path_keeps_another_paths_in_flight_answer() {
        let _cache_still = crate::memo::probe_cache_test_gate::exclusive();
        let (git, release, _gate) = gated_git("other-path");
        let repo = git._scope.path().join("repo");
        let other = git._scope.path().join("other");
        std::fs::create_dir_all(repo.join(".git")).expect("fixture git dir");
        let shim = git.shim.clone();
        std::thread::scope(|scope| {
            let probe = scope.spawn(|| {
                crate::init_client_identity::with_host_git(shim.as_path(), || is_worktree(&repo))
            });
            wait_for_invocations(&git, 1);
            invalidate_worktree_path(&other);
            std::fs::write(&release, b"").expect("release gate");
            assert!(probe.join().expect("probe thread"));
        });
        crate::init_client_identity::with_host_git(git.shim.as_path(), || {
            assert!(is_worktree(&repo));
        });
        assert_eq!(git.invocations(), 1);
    }

    #[test]
    fn failed_git_spawns_do_not_poison_the_probe_cache() {
        let _cache_still = crate::memo::probe_cache_test_gate::exclusive();
        let git = CountingGit::new("no-poison", "https://example/repo.git");
        let repo = git._scope.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).expect("fixture git dir");
        let missing = git._scope.path().join("no-such-git");
        crate::init_client_identity::with_host_git(missing.as_path(), || {
            assert!(!is_worktree(&repo));
            assert!(origin_matches(&repo, "https://example/repo.git").is_err());
        });
        crate::init_client_identity::with_host_git(git.shim.as_path(), || {
            assert!(is_worktree(&repo));
            assert!(origin_matches(&repo, "https://example/repo.git").is_ok());
        });
    }

    #[test]
    fn nonzero_git_exit_pins_the_negative_answer() {
        let _cache_still = crate::memo::probe_cache_test_gate::exclusive();
        // Git's exit status is the semantic authority: a nonzero
        // refusal (broken repository) is definitive and memoizes,
        // unlike a spawn failure, which re-probes.
        let git = CountingGit::failing("nonzero");
        let repo = git._scope.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).expect("fixture git dir");
        crate::init_client_identity::with_host_git(git.shim.as_path(), || {
            assert!(!is_worktree(&repo));
            assert!(!is_worktree(&repo));
            assert_eq!(
                origin_matches(&repo, "https://example/repo.git"),
                Err("<missing>".to_string())
            );
            assert_eq!(
                origin_matches(&repo, "https://example/repo.git"),
                Err("<missing>".to_string())
            );
        });
        assert_eq!(git.invocations(), 2);
    }

    /// A home with one descriptor per entry: file name and text.
    fn discovery_home(
        tag: &str,
        descriptors: &[(String, String)],
    ) -> (dot_test_support::TempDir, PathBuf) {
        let scope = dot_test_support::TempDir::new(tag).expect("home");
        let conf = scope.path().join("conf");
        std::fs::create_dir(&conf).expect("conf");
        for (name, text) in descriptors {
            std::fs::write(conf.join(name), text).expect("descriptor");
        }
        (scope, conf)
    }

    /// Discover every descriptor in `conf`, selected by a profile or not.
    fn discover_all(home: &Path, conf: &Path, selected: &[&str]) -> (State, Result<(), Error>) {
        let mut state = State::default();
        let inputs = Inputs {
            home: home.to_string_lossy().into(),
            xdg_config: String::new(),
            discovery_silent: true,
            profiles_present: !selected.is_empty(),
            selected: selected.iter().map(|name| (*name).into()).collect(),
            platform: Some("linux".into()),
            termux: false,
            host: Some("example".into()),
            euid: unsafe { libc::geteuid() },
        };
        let matches = MatchInputs {
            platform: Some("linux".into()),
            termux: false,
            host: Some("example".into()),
        };
        let result = discover(&mut state, conf, &conf.to_string_lossy(), &inputs, &matches);
        (state, result)
    }

    /// Discovery's questions overlap: every checkout's first probe waits
    /// until all of them have started, which a serial loop never reaches.
    #[test]
    fn discovery_asks_all_checkouts_side_by_side() {
        let _cache_still = crate::memo::probe_cache_test_gate::exclusive();
        let descriptors: Vec<(String, String)> = ["one", "two", "three"]
            .iter()
            .map(|name| {
                let text = "url=https://example/repo.git\n".to_string();
                (format!("10-{name}.conf"), text)
            })
            .collect();
        for selected in [&["one", "two", "three"][..], &[]] {
            let git = CountingGit::with_body(
                "prime",
                "log=\"$(dirname \"$0\")/invocations.log\"\ntries=0\nwhile [ \"$3\" = rev-parse ] && [ \"$(wc -l <\"$log\")\" -lt 3 ]; do\n  tries=$((tries + 1))\n  [ \"$tries\" -lt 2000 ] || exit 1\n  sleep 0.01\ndone\nif [ \"$3\" = rev-parse ]; then printf '%s\\n' \"$2\"; else printf '%s\\n' https://example/repo.git; fi\n",
            );
            let (home, conf) = discovery_home("prime-home", &descriptors);
            for name in ["one", "two", "three"] {
                std::fs::create_dir_all(home.path().join(format!(".dotfiles-{name}")).join(".git"))
                    .expect("checkout");
            }
            crate::init_client_identity::with_host_git(git.shim.as_path(), || {
                let (state, result) = discover_all(home.path(), &conf, selected);
                assert!(result.is_ok(), "{:?}", state.discovery_error);
                assert_eq!(state.active_names, ["one", "three", "two"]);
            });
            // The loop decided from the same answers.
            assert_eq!(git.invocations(), 6);
        }
    }

    /// Many overlays of every kind, again and again: the answers must never
    /// end up with another overlay, and the order stays that of the files.
    #[test]
    fn stress_side_by_side_discovery_decides_like_a_serial_one() {
        let _cache_still = crate::memo::probe_cache_test_gate::exclusive();
        const KINDS: [&str; 6] = ["good", "other", "missing", "broken", "local", "elsewhere"];
        let names: Vec<String> = (0..24)
            .map(|index| format!("{}{index:02}", KINDS[index % KINDS.len()]))
            .collect();
        let descriptors: Vec<(String, String)> = names
            .iter()
            .enumerate()
            .map(
                |(index, name)| match name.trim_end_matches(char::is_numeric) {
                    "local" => (
                        format!("{index:02}-{name}.local.conf"),
                        format!("sync=none\npath=~/.dotfiles-{name}\n"),
                    ),
                    kind => (
                        format!("{index:02}-{name}.conf"),
                        format!(
                            "url=https://example/{name}.git\n{}",
                            if kind == "elsewhere" {
                                "hosts=nowhere\n"
                            } else {
                                ""
                            }
                        ),
                    ),
                },
            )
            .collect();
        let selected: Vec<&str> = names.iter().map(String::as_str).collect();
        // Each checkout answers with its own name, late by a varying time.
        let git = CountingGit::with_body(
            "stress",
            "name=${2##*/.dotfiles-}\nsleep \"0.0$(($$ % 5))\"\ncase $name in broken*) exit 1 ;; other*) name=other ;; esac\nif [ \"$3\" = rev-parse ]; then printf '%s\\n' \"$2\"; else printf 'https://example/%s.git\\n' \"$name\"; fi\n",
        );
        for round in 0..6 {
            let (home, conf) = discovery_home("stress-home", &descriptors);
            for name in names.iter().filter(|name| !name.starts_with("missing")) {
                std::fs::create_dir_all(home.path().join(format!(".dotfiles-{name}")).join(".git"))
                    .expect("checkout");
                std::fs::create_dir_all(home.path().join(format!(".dotfiles-{name}/home")))
                    .expect("overlay files");
            }
            let selected = if round % 2 == 0 { &selected[..] } else { &[] };
            crate::init_client_identity::with_host_git(git.shim.as_path(), || {
                let (state, result) = discover_all(home.path(), &conf, selected);
                assert!(result.is_ok(), "{:?}", state.discovery_error);
                let of = |kinds: &[&str]| -> Vec<String> {
                    names
                        .iter()
                        .filter(|name| kinds.iter().any(|kind| name.starts_with(kind)))
                        .cloned()
                        .collect()
                };
                assert_eq!(state.active_names, of(&["good", "local"]), "round {round}");
                assert_eq!(
                    state.eligible_names,
                    of(&["good", "other", "missing", "broken", "local"]),
                    "round {round}"
                );
            });
        }
    }

    /// Discovery stops at an invalid descriptor and skips a second overlay of
    /// the same name. Nothing may ask Git about those: it could take long.
    #[test]
    fn priming_asks_nothing_that_discovery_would_not_ask() {
        let _cache_still = crate::memo::probe_cache_test_gate::exclusive();
        let good = || "url=https://example/repo.git\n".to_string();
        let git = CountingGit::new("prime-stop", "https://example/repo.git");
        crate::init_client_identity::with_host_git(git.shim.as_path(), || {
            for selected in [&["bad", "one", "two"][..], &[]] {
                let (home, conf) = discovery_home(
                    "prime-stop-home",
                    &[
                        ("10-bad.conf".into(), "sync=never\n".into()),
                        ("20-one.conf".into(), good()),
                        ("30-two.conf".into(), good()),
                    ],
                );
                for name in ["one", "two"] {
                    std::fs::create_dir_all(
                        home.path().join(format!(".dotfiles-{name}")).join(".git"),
                    )
                    .expect("checkout");
                }
                let (_, result) = discover_all(home.path(), &conf, selected);
                assert!(result.is_err());
                assert_eq!(git.invocations(), 0);
            }
            let (home, conf) = discovery_home(
                "prime-same-home",
                &[
                    ("10-one.conf".into(), good()),
                    ("20-one.conf".into(), good()),
                    ("30-two.conf".into(), good()),
                ],
            );
            for name in ["one", "two"] {
                std::fs::create_dir_all(home.path().join(format!(".dotfiles-{name}")).join(".git"))
                    .expect("checkout");
            }
            let (state, result) = discover_all(home.path(), &conf, &[]);
            assert!(result.is_ok(), "{:?}", state.discovery_error);
            assert_eq!(state.active_names, ["one", "two"]);
            assert_eq!(git.invocations(), 4);
        });
    }

    #[test]
    fn priming_leaves_a_single_checkout_to_discovery() {
        let _cache_still = crate::memo::probe_cache_test_gate::exclusive();
        let git = CountingGit::new("prime-one", "https://example/repo.git");
        let repo = git._scope.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).expect("fixture git dir");
        let records = [format!(
            "name|{}|https://example/repo.git|conf|false|git",
            repo.display()
        )];
        crate::init_client_identity::with_host_git(git.shim.as_path(), || {
            prime_checkouts(&records, "/home/example");
        });
        assert_eq!(git.invocations(), 0);
    }
}
