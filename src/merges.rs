//! Merge-hook orchestration helpers (slices 7 and 45: merge layer).
//!
//! Ports the dependency-light majority of `lib/dot/merges.sh`:
//! label derivation, serial detection, job-count selection, result
//! summaries, progress details, hook-spec collection (sort keys,
//! identity checks, duplicate detection, and the `LC_ALL=C` sort),
//! and the merge-result parse plus render halves of
//! `_print_merge_result`.
//!
//! The coordinator below owns the remaining update path: discovery through
//! the shared extension-trust checks, bounded batches, serial barriers, and
//! deterministic result replay. It deliberately keeps the worker itself in
//! the private `hook_worker` module, the only boundary allowed to execute hook
//! code.
//!
//! Everything here is a pure function of explicit inputs. Job
//! counts and verbosity knobs read no ambient state: callers pass
//! the already-read `DOT_MERGE_JOBS` / `DOT_UPDATE_JOBS` /
//! `DOT_VERBOSE` / `DOT_QUIET` values (empty when unset), UI widths
//! and renderer flags arrive explicitly like the [`crate::progress_ui`]
//! twins take them, and the CPU probe runs the same `getconf` /
//! `uname` / `sysctl` chain as the shell so differential tests
//! observe both sides on the same machine.

use std::collections::{HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Instant;

use crate::progress_ui::{self, Heartbeat, Palette};

/// Strip one trailing `suffix` from `name`, like the shell
/// `${_base%.sh}` / `${_base%.serial}` (exactly one occurrence).
fn strip_one<'a>(name: &'a [u8], suffix: &[u8]) -> &'a [u8] {
    name.strip_suffix(suffix).unwrap_or(name)
}

/// `_merge_hook_specs` sort key: basename without one trailing
/// `.sh`, then one trailing `.serial` (exactly one occurrence each,
/// like the shell `${var%.sh}` / `${var%.serial}`). Byte-oriented.
pub fn spec_key(script: &OsStr) -> OsString {
    let bytes = script.as_bytes();
    let base = match bytes.iter().rposition(|byte| *byte == b'/') {
        Some(index) => &bytes[index + 1..],
        None => bytes,
    };
    OsString::from_vec(strip_one(strip_one(base, b".sh"), b".serial").to_vec())
}

/// `_merge_label_from_script`: the [spec key](spec_key), then the
/// text after a leading `<digits><-|_>` sequence
/// (`^[0-9]+[-_](.+)$`). Byte-oriented like the shell match.
pub fn label_from_script(path: &OsStr) -> OsString {
    let key = spec_key(path);
    let stem = key.as_bytes();
    let mut digits = 0;
    while digits < stem.len() && stem[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits > 0 && stem.len() > digits + 1 && (stem[digits] == b'-' || stem[digits] == b'_') {
        return OsString::from_vec(stem[digits + 1..].to_vec());
    }
    key
}

/// True for an all-ASCII-digit, non-empty job count (`case ''
/// | *[!0-9]*` rejects everything else, checked byte-wise under
/// `LC_ALL=C`).
pub(crate) fn is_count(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Normalize one `*_JOBS` value: valid counts pass through verbatim
/// (the shell prints `$_jobs` unchanged, leading zeros included);
/// anything else defers to `fallback`. Zero in any width means one
/// worker (`[[ $_jobs -lt 1 ]]`).
fn normalize_jobs(raw: &str, fallback: &str) -> String {
    if !is_count(raw) {
        return fallback.to_string();
    }
    if raw.bytes().all(|byte| byte == b'0') {
        return "1".to_string();
    }
    raw.to_string()
}

/// Pure kernel of `_dot_update_cpu_count`: pick from the already-run
/// `getconf _NPROCESSORS_ONLN` output, `uname -s`, and `sysctl -n
/// hw.ncpu` output. Unparsable means four workers.
pub fn cpu_count_select(getconf: &str, uname_s: &str, sysctl: &str) -> String {
    let mut probed = getconf;
    if probed.is_empty() && uname_s == "Darwin" {
        probed = sysctl;
    }
    normalize_jobs(probed, "4")
}

/// Run one helper binary, returning trimmed stdout (`None` when
/// the probe itself could not run, so callers can tell a failed
/// spawn from empty output).
fn probe(program: &str, args: &[&str]) -> Option<String> {
    if crate::cancellation::check().is_err() {
        return None;
    }
    let mut command = std::process::Command::new(program);
    command.args(args).stdin(std::process::Stdio::null());
    let output = crate::cleanup::run_session_output(
        command,
        None,
        crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
        crate::cleanup::LingerPolicy::Strict,
    );
    match output {
        Ok(output) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        _ => None,
    }
}

/// Memoized CPU count. The merge phase resolves worker counts more
/// than once per update, and the online-processor answer cannot
/// change mid-process. Only a successful `getconf` memoizes: a
/// failed spawn keeps today's uncached fallback instead of pinning
/// the default worker count.
static CPU_COUNT_MEMO: crate::memo::Memo<String> = crate::memo::Memo::new();

/// `_dot_update_cpu_count`: `getconf`, Darwin `sysctl` fallback,
/// default four.
pub fn cpu_count() -> String {
    cpu_count_inner(&CPU_COUNT_MEMO, probe)
}

fn cpu_count_inner(
    memo: &crate::memo::Memo<String>,
    probe: impl Fn(&str, &[&str]) -> Option<String>,
) -> String {
    if let Some(cached) = memo.get() {
        return cached;
    }
    let getconf = probe("getconf", &["_NPROCESSORS_ONLN"]);
    let raw = getconf.as_deref().unwrap_or("");
    let uname = if raw.is_empty() {
        probe("uname", &["-s"])
    } else {
        Some(String::new())
    };
    let uname = uname.as_deref().unwrap_or("");
    let sysctl = if raw.is_empty() && uname == "Darwin" {
        probe("sysctl", &["-n", "hw.ncpu"])
    } else {
        Some(String::new())
    };
    let result = cpu_count_select(raw, uname, sysctl.as_deref().unwrap_or(""));
    if let Some(value) = getconf.map(|_| result.clone()) {
        memo.set(value);
    }
    result
}

/// `_dot_update_jobs`: `DOT_UPDATE_JOBS` when numeric, else the CPU
/// count. Minimum one.
pub fn update_jobs(dot_update_jobs: &str) -> String {
    normalize_jobs(dot_update_jobs, &cpu_count())
}

/// `_merge_parallel_jobs`: `DOT_MERGE_JOBS` when numeric, else the
/// update-job count. Minimum one.
pub fn parallel_jobs(dot_merge_jobs: &str, dot_update_jobs: &str) -> String {
    let fallback = update_jobs(dot_update_jobs);
    normalize_jobs(dot_merge_jobs, &fallback)
}

/// `_merge_summary`: `1 config merged` / `N configs merged`.
/// Counts arrive canonical from shell arithmetic upstream, so only
/// the `== 1` singular needs matching.
pub fn summary(count: i64) -> String {
    if count == 1 {
        "1 config merged".to_string()
    } else {
        format!("{count} configs merged")
    }
}

/// `_merge_failure_summary`: `1 config hook failed` /
/// `N config hooks failed`.
pub fn failure_summary(count: i64) -> String {
    if count == 1 {
        "1 config hook failed".to_string()
    } else {
        format!("{count} config hooks failed")
    }
}

/// `_merge_warning_summary`: `<ok summary>, <failure summary>`.
/// The shell subtracts with `$(( ))`, so `total < failed` prints a
/// negative succeeded count rather than saturating.
pub fn warning_summary(total: i64, failed: i64) -> String {
    format!("{}, {}", summary(total - failed), failure_summary(failed))
}

/// `_merge_progress_detail`: the hook label cell plus bar for
/// `done/total`. Merge hook filenames already define the durable
/// hook identity, so this stays generic over the label exactly like
/// the shell wrapper over `_ui_progress_detail_with_label` (no
/// suffix, caller-pinned widths and renderer flags).
pub fn progress_detail(
    label: &[u8],
    done: i64,
    total: i64,
    label_width: &str,
    bar_width: &str,
    ascii: bool,
    multibyte: bool,
) -> Vec<u8> {
    progress_ui::progress_detail_with_label(
        label,
        done,
        total,
        None,
        label_width,
        bar_width,
        ascii,
        multibyte,
    )
}

/// The `run_merges` per-hook progress branch: verbose keeps the
/// plain `label done/total` row, while normal mode renders the bar
/// detail through [`progress_detail`] like the other stages.
#[allow(clippy::too_many_arguments)] // one rendering context, like `progress_detail`
pub fn hook_progress_detail(
    label: &[u8],
    done: i64,
    total: i64,
    verbose: bool,
    bar_width: &str,
    ascii: bool,
    multibyte: bool,
) -> Vec<u8> {
    if verbose {
        format!("{} {done}/{total}", String::from_utf8_lossy(label)).into_bytes()
    } else {
        progress_detail(label, done, total, "18", bar_width, ascii, multibyte)
    }
}

/// `[[ "${DOT_UI_TOTAL:-0}" -gt 0 ]]`: hook progress renders only
/// for counted UI, like the shell gate around both branches.
fn counted_ui(raw: Option<&str>) -> bool {
    raw.and_then(progress_ui::arith_value)
        .is_some_and(|value| value > 0)
}

fn trim_bytes(line: &[u8]) -> &[u8] {
    let shell_space = |byte: &u8| matches!(*byte, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r');
    let start = line
        .iter()
        .position(|byte| !shell_space(byte))
        .unwrap_or(line.len());
    let end = line
        .iter()
        .rposition(|byte| !shell_space(byte))
        .map_or(start, |index| index + 1);
    &line[start..end]
}

/// Whether a hook's first output line is its title rather than a
/// diagnostic. Hooks conventionally open with one (`dot_hook_log "  Agent
/// rules"` from `agent-rules`), which reads better as the row name than the
/// hook key does, and the release before the key-named rows showed it there.
///
/// Words are runs of ASCII letters and digits, compared case-insensitively.
/// A line with a `:` is output (`warning: …`, `tmux: …`), never a title.
/// Otherwise the line names the hook when it:
/// - is the key's trailing words, more than one of them or the whole key
///   (`Codex trust` from `zz-codex-trust`; a lone trailing `settings` from
///   `opencode-settings` would hide which hook ran);
/// - starts with the key's words (`Claude Code` from `claude`);
/// - spells the key with other spacing (`VS Code` from `vscode`);
/// - is a short title, at most three words, that abbreviates to the key:
///   same first letter, the key's letters in order (`GitHub CLI` from `gh`,
///   `Neovim` from `nvim`);
/// - is a short title, at most four words, that starts with the first word
///   of a multi-word key (`Git (home config)` from `git-home`).
///
/// Leading ordering words of the key (`zz`, digits) are ignored first.
fn names_hook(line: &[u8], name: &[u8]) -> bool {
    fn words(text: &[u8]) -> Vec<Vec<u8>> {
        text.split(|byte| !byte.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(<[u8]>::to_ascii_lowercase)
            .collect()
    }
    /// Whether every byte of `short` appears in `long`, in order.
    fn abbreviates(short: &[u8], long: &[u8]) -> bool {
        let mut rest = long.iter();
        short.iter().all(|byte| rest.any(|other| other == byte))
    }
    if line.contains(&b':') {
        return false;
    }
    let title = words(line);
    // Ordering prefixes (`zz-`, `10-`) only sort the hook; titles never
    // repeat them, so a one-word name after one must still match.
    let mut key = words(name);
    while key.len() > 1
        && key[0]
            .iter()
            .all(|byte| byte.is_ascii_digit() || *byte == b'z')
    {
        key.remove(0);
    }
    if title.is_empty() || key.is_empty() {
        return false;
    }
    let (title_text, key_text) = (title.concat(), key.concat());
    (key.ends_with(&title) && (title.len() > 1 || title == key))
        || title.starts_with(&key)
        || title_text == key_text
        || (title.len() <= 3
            && key_text.len() > 1
            && title_text[0] == key_text[0]
            && abbreviates(&key_text, &title_text))
        || (key.len() > 1 && title.len() <= 4 && title[0] == key[0])
}

/// Split a hook's captured output the way `_print_merge_result` reads it:
/// shell-whitespace-trimmed lines with empties dropped; the first surviving
/// line is the display label (the [script-stem label](label_from_script)
/// when there is none) and the rest are detail rows. Splits on `\n` only,
/// so a `\r` stays content like it does for the shell `read`. Bytes are
/// preserved: Bash variables retain every byte except NUL, so lossy UTF-8
/// conversion at this boundary would silently rewrite user-authored hook
/// diagnostics.
fn result_label_bytes(script: &OsStr, log: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
    // `read -r` stores each shell line in a Bash variable, which discards NUL
    // bytes while preserving other non-UTF-8 bytes.
    let shell_bytes: Vec<u8> = log.iter().copied().filter(|byte| *byte != 0).collect();
    let mut rows = shell_bytes
        .split(|byte| *byte == b'\n')
        .map(trim_bytes)
        .filter(|line| !line.is_empty());
    let label = rows
        .next()
        .map(<[u8]>::to_vec)
        .unwrap_or_else(|| label_from_script(script).as_bytes().to_vec());
    (label, rows.map(<[u8]>::to_vec).collect())
}

/// `_print_merge_result` render half: one `_ui_item` row with the
/// [`progress_ui::duration_ms`] trailer, then one `_ui_detail` row
/// per detail line. Takes the already-resolved label plus details; the log
/// file read stays with the caller.
#[allow(clippy::too_many_arguments)] // positional parity with the ported shell function
pub fn render_result(
    palette: &Palette,
    quiet: bool,
    live_active: bool,
    status: &[u8],
    label: &[u8],
    elapsed_ms: i64,
    details: &[Vec<u8>],
    multibyte: bool,
) -> (Vec<u8>, bool) {
    let duration = progress_ui::duration_ms(elapsed_ms);
    let (mut out, mut live_active) = progress_ui::item(
        palette,
        quiet,
        live_active,
        status,
        label,
        Some(&duration),
        multibyte,
    );
    for line in details {
        let (chunk, live) = progress_ui::detail(palette, quiet, live_active, line, multibyte);
        out.extend_from_slice(&chunk);
        live_active = live;
    }
    (out, live_active)
}

/// Failures collecting hook specs before the `LC_ALL=C` sort. Both
/// abort discovery with exit 1 after one stderr line, like the
/// shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecError {
    /// A script whose sort key matches no hook identity; carries
    /// the script basename, which is what the shell prints.
    InvalidIdentity(OsString),
    /// Two scripts claiming one identity (group 2 of the match).
    DuplicateIdentity(OsString),
}

impl std::fmt::Display for SpecError {
    /// The shell stderr line for this failure.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpecError::InvalidIdentity(name) => write!(
                formatter,
                "dot: invalid merge-hook identity: {}",
                name.to_string_lossy()
            ),
            SpecError::DuplicateIdentity(identity) => write!(
                formatter,
                "dot: duplicate merge-hook identity: {}",
                identity.to_string_lossy()
            ),
        }
    }
}

/// Basename of a script path, byte-oriented.
fn spec_basename(script: &OsStr) -> &OsStr {
    let bytes = script.as_bytes();
    match bytes.iter().rposition(|byte| *byte == b'/') {
        Some(index) => OsStr::from_bytes(&bytes[index + 1..]),
        None => script,
    }
}

/// Strip one optional `<digits><-|_>` prefix, returning the
/// remainder. A digit run without its separator is not a prefix —
/// the regex backtracks the same way.
fn strip_count_prefix(key: &[u8]) -> Option<&[u8]> {
    let digits = key.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    match key.get(digits) {
        Some(b'-') | Some(b'_') => Some(&key[digits + 1..]),
        _ => None,
    }
}

/// True for `[a-z][a-z0-9-]*` over bytes (`LC_ALL=C`, ASCII only).
fn is_identity_tail(tail: &[u8]) -> bool {
    let mut bytes = tail.iter();
    match bytes.next() {
        Some(byte) if byte.is_ascii_lowercase() => {}
        _ => return false,
    }
    bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// `_merge_hook_specs` identity check:
/// `^([0-9]+[-_])?([a-z][a-z0-9-]*)$` over the [sort key](spec_key),
/// returning group 2. Byte-oriented like the shell match under
/// `LC_ALL=C`.
pub fn spec_identity(key: &OsStr) -> Option<OsString> {
    let bytes = key.as_bytes();
    if let Some(tail) = strip_count_prefix(bytes) {
        if is_identity_tail(tail) {
            return Some(OsString::from_vec(tail.to_vec()));
        }
    }
    if is_identity_tail(bytes) {
        return Some(key.to_os_string());
    }
    None
}

/// Pure kernel of `_merge_hook_specs`: sort keys, identity checks,
/// and duplicate detection over caller-supplied script paths, then
/// the `LC_ALL=C sort` over the `<key><tab><script>` lines.
/// Callers pass paths in glob order so first-offense errors match
/// the shell; native discovery performs the trust validation
/// (enablement, root, directory, and file checks) before this kernel.
pub fn collect_specs(scripts: &[&OsStr]) -> Result<Vec<(OsString, OsString)>, SpecError> {
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut rows: Vec<(Vec<u8>, OsString, OsString)> = Vec::new();
    for script in scripts {
        let key = spec_key(script);
        let identity = spec_identity(&key)
            .ok_or_else(|| SpecError::InvalidIdentity(spec_basename(script).to_os_string()))?;
        if !seen.insert(identity.as_bytes().to_vec()) {
            return Err(SpecError::DuplicateIdentity(identity));
        }
        let mut line = key.as_bytes().to_vec();
        line.push(b'\t');
        line.extend_from_slice(script.as_bytes());
        rows.push((line, key, script.to_os_string()));
    }
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(rows
        .into_iter()
        .map(|(_, key, script)| (key, script))
        .collect())
}

/// A validated merge-hook entry point in declaration order.
#[derive(Debug, Clone)]
pub(crate) struct Hook {
    key: OsString,
    script: PathBuf,
}

/// Merge discovery fails before any hook runs. The string is already the
/// shell-compatible diagnostic emitted by `_merge_hook_specs`.
#[derive(Debug)]
pub(crate) struct DiscoveryError(String);

/// Native inputs for the one `Configs` stage. Discovery owns the extension
/// trust envelope; the worker owns only a previously validated entry point.
pub(crate) struct RunInputs<'a> {
    pub(crate) runtime: &'a crate::app::Runtime,
    pub(crate) update_lock_token: Option<&'a str>,
    pub(crate) extension_inputs: crate::extension_trust::Inputs,
    pub(crate) extensions_enabled: bool,
    pub(crate) overlays: &'a [String],
    pub(crate) tmp: &'a Path,
    pub(crate) update_jobs: Option<&'a str>,
    pub(crate) merge_jobs: Option<&'a str>,
    pub(crate) verbose: bool,
    pub(crate) quiet: bool,
    pub(crate) force: bool,
    pub(crate) palette: &'a Palette,
    pub(crate) multibyte: bool,
    pub(crate) ascii: bool,
    /// `DOT_UI_TOTAL`: counted UI renders hook progress.
    pub(crate) ui_total: Option<&'a str>,
    /// Progress bar width for the non-verbose hook detail.
    pub(crate) bar_width: &'a str,
    pub(crate) log: &'a crate::log::Log,
    /// Whether somebody reads along. A log of the run keeps everything, since
    /// the machine with the file may be gone when it is read.
    pub(crate) stderr_terminal: bool,
}

/// Result of the coordinator. A nonzero status means one or more discovered
/// hooks failed, matching `_run_merges` after it has rendered every result.
pub(crate) struct Outcome {
    pub(crate) status: i32,
    /// `(hook key, last line of its output)` for each failed hook, in
    /// replay order, for the update's failure record. Empty when the
    /// coordinator failed before any hook ran.
    pub(crate) failures: Vec<(String, String)>,
    /// `(hook key, warning)` for each warning of a hook that succeeded, in
    /// replay order. `None` when the hooks did not run, so that nothing is
    /// known about the warnings of the run before.
    pub(crate) warnings: Option<Vec<(String, String)>>,
}

impl Outcome {
    /// A coordinator-level result with no per-hook failures.
    pub(crate) fn status(status: i32) -> Self {
        Self {
            status,
            failures: Vec::new(),
            warnings: None,
        }
    }
}

/// `_merge_hook_specs`: validate the configured extension root and directory,
/// validate each visible `*.sh`, then preserve the shell's key sort and
/// identity checks. A missing directory is an empty successful inventory.
fn discover(inputs: &RunInputs<'_>) -> Result<Vec<Hook>, DiscoveryError> {
    if !inputs.extensions_enabled {
        return Ok(Vec::new());
    }
    let root = &inputs.extension_inputs.extensions_dir;
    if !crate::extension_trust::root_validate(root, inputs.extension_inputs.euid) {
        return Err(DiscoveryError(format!(
            "dot: unsafe extension root: {root}"
        )));
    }
    let hooks = Path::new(root).join("merge-hooks.d");
    let present = hooks.exists()
        || std::fs::symlink_metadata(&hooks).is_ok_and(|meta| meta.file_type().is_symlink());
    if !present {
        return Ok(Vec::new());
    }
    if !crate::extension_trust::directory_validate(&hooks, root, inputs.extension_inputs.euid) {
        return Err(DiscoveryError(format!(
            "dot: unsafe merge-hook directory: {}",
            hooks.display()
        )));
    }
    let entries = std::fs::read_dir(&hooks).map_err(|_| {
        DiscoveryError(format!(
            "dot: unsafe merge-hook directory: {}",
            hooks.display()
        ))
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let name = entry
            .map_err(|_| {
                DiscoveryError(format!(
                    "dot: unsafe merge-hook directory: {}",
                    hooks.display()
                ))
            })?
            .file_name();
        if !name.as_bytes().starts_with(b".") && name.as_bytes().ends_with(b".sh") {
            names.push(name);
        }
    }
    names.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    let mut scripts = Vec::with_capacity(names.len());
    for name in names {
        let script = hooks.join(name);
        if !crate::extension_trust::file_validate(
            &script,
            &inputs.extension_inputs,
            inputs.overlays,
        ) {
            return Err(DiscoveryError(format!(
                "dot: unsafe merge hook: {}",
                script.display()
            )));
        }
        scripts.push(script);
    }
    let refs: Vec<&OsStr> = scripts.iter().map(|script| script.as_os_str()).collect();
    let rows = collect_specs(&refs).map_err(|error| DiscoveryError(error.to_string()))?;
    Ok(rows
        .into_iter()
        .map(|(key, script)| Hook {
            key,
            script: PathBuf::from(script),
        })
        .collect())
}

/// Allocate one coordinator-owned private directory. Its random suffix is
/// internal; only the 0700 ownership boundary crosses into worker validation.
fn scratch(root: &Path) -> Option<PathBuf> {
    for _ in 0..crate::temp::TMP_RETRIES {
        let path = root.join(format!("dot.{}", crate::temp::random_suffix()));
        match std::fs::create_dir(&path) {
            Ok(()) => {
                if std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).is_ok()
                    && crate::temp::private_dir_validate(&path).is_ok()
                {
                    return Some(path);
                }
                let _ = std::fs::remove_dir(&path);
                return None;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// One completed worker record. Its position in the vector is the durable
/// replay order, independent of scheduling completion order.
struct ResultRecord {
    hook: Hook,
    rc: i32,
    output: Vec<u8>,
    /// The worker's failure note as one detail line (`exited with status N
    /// at <file>:<line>: <command>`), for a failed hook that left one.
    note: Option<Vec<u8>>,
    /// Set when the hook's session could not be torn down.
    cleanup: Option<Teardown>,
    has_merge: bool,
    /// What the hook warned about, one cleaned line per warning. Shown only
    /// for a hook that succeeded; the output of a failed one has them too.
    warnings: Vec<String>,
    elapsed_ms: i64,
}

/// What a merge record keeps of an incomplete teardown.
struct Teardown {
    /// The one-line `cleanup incomplete: …` detail.
    detail: Vec<u8>,
    /// The hook also failed on its own (see [`crate::hook_worker::hook_failed`]).
    hook_failed: bool,
}

impl ResultRecord {
    /// The capture as rendered: the hook's own output, then the note line, so
    /// even a hook that failed silently (a bare `|| return 1`) names the line
    /// that stopped it, then what its teardown left running.
    fn shown_output(&self) -> std::borrow::Cow<'_, [u8]> {
        let extra = [
            self.note.as_deref(),
            self.cleanup.as_ref().map(|cleanup| &cleanup.detail[..]),
        ];
        if extra.iter().all(Option::is_none) {
            return std::borrow::Cow::Borrowed(&self.output);
        }
        let mut shown = self.output.clone();
        for line in extra.into_iter().flatten() {
            if !shown.is_empty() && !shown.ends_with(b"\n") {
                shown.push(b'\n');
            }
            shown.extend_from_slice(line);
            shown.push(b'\n');
        }
        std::borrow::Cow::Owned(shown)
    }

    /// Whether only the teardown failed: the hook itself succeeded, so the
    /// row reads `cleanup incomplete` rather than `failed`.
    fn only_cleanup_failed(&self) -> bool {
        self.cleanup
            .as_ref()
            .is_some_and(|cleanup| !cleanup.hook_failed)
    }

    /// The recorded failure detail. A hook that failed on its own records its
    /// own cause, as below, falling back to the teardown detail when it gave
    /// none; one that only left a process running records the teardown.
    fn failure_detail(&self) -> String {
        let teardown = || {
            self.cleanup
                .as_ref()
                .map(|cleanup| crate::update_status::last_line(&cleanup.detail))
                .unwrap_or_default()
        };
        if self.only_cleanup_failed() {
            // The hook's own last line describes a run that succeeded.
            return teardown();
        }
        // A bare title names the hook, not the cause; with no note to stand
        // in for it, the teardown detail says more.
        if self.cleanup.is_some() && self.note.is_none() && self.title_only() {
            return teardown();
        }
        let own = self.hook_failure_detail();
        if own.is_empty() { teardown() } else { own }
    }

    /// The hook's own failure detail. Its own last line usually names the
    /// cause (hooks warn just before they fail), so it wins; the note stands
    /// in for a hook that printed nothing but its opening title (`Git`),
    /// which names the hook rather than the cause.
    fn hook_failure_detail(&self) -> String {
        let own = crate::update_status::last_line(&self.output);
        let Some(note) = &self.note else {
            return own;
        };
        if own.is_empty() || self.title_only() {
            crate::update_status::last_line(note)
        } else {
            own
        }
    }

    /// The hook printed nothing but its opening title.
    fn title_only(&self) -> bool {
        let (first, rest) = result_label_bytes(&self.hook.key, &self.output);
        rest.is_empty() && names_hook(&first, label_from_script(&self.hook.key).as_bytes())
    }
}

/// State shared by every batch in one Configs stage. Keeping scheduling state
/// together makes the serial-barrier loop explicit without a wide positional
/// argument list.
struct BatchState<'a> {
    root: &'a Path,
    merge_index: usize,
    total: usize,
    overlays: &'a [Vec<u8>],
}

fn run_one(
    inputs: &RunInputs<'_>,
    hook: Hook,
    index: usize,
    root: &Path,
    overlays: &[Vec<u8>],
) -> ResultRecord {
    let temporary = root.join(format!("worker.{index}"));
    let ready = std::fs::create_dir(&temporary)
        .and_then(|()| std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o700)))
        .is_ok()
        && crate::temp::private_dir_validate(&temporary).is_ok();
    if !ready {
        return ResultRecord {
            hook,
            rc: 1,
            output: b"dot: cannot create private merge-hook TMPDIR\n".to_vec(),
            note: None,
            cleanup: None,
            has_merge: false,
            warnings: Vec::new(),
            elapsed_ms: 0,
        };
    }
    let result = root.join(format!("{index:03}.has_merge"));
    // Serial barriers reuse the batch-local worker numbers. A failed worker
    // must not inherit a prior batch's marker and look as though it ran.
    let _ = std::fs::remove_file(&result);
    let created = crate::overlay_context::create_current(
        &temporary,
        "merge",
        "active",
        "none",
        overlays,
        &inputs.extension_inputs.home,
        inputs.extension_inputs.euid,
    );
    let started = Instant::now();
    let (rc, output, cleanup) = match created {
        Ok((context, token)) => {
            let mut worker = crate::hook_worker::Worker::for_update(
                inputs.runtime,
                &crate::hook_worker::UpdateEnvironment {
                    extensions_dir: &inputs.extension_inputs.extensions_dir,
                    overlay_manifest: &inputs.extension_inputs.manifest,
                    update_lock_token: inputs.update_lock_token,
                    quiet: inputs.quiet,
                    force: inputs.force,
                    verbose: inputs.verbose,
                },
            );
            let outcome = worker.merge(&hook.script, &temporary, &result, &context, &token);
            (outcome.rc, outcome.output, outcome.cleanup)
        }
        Err(_) => (1, Vec::new(), None),
    };
    let has_merge = std::fs::read_to_string(&result)
        .ok()
        .is_some_and(|value| value.trim() == "1");
    let (note, cleanup) = worker_reports(rc, cleanup.as_ref(), || {
        crate::doctor_orchestrator::FailureNote::read(&result)
    });
    let warnings = read_warnings(&result);
    let _ = std::fs::remove_dir_all(&temporary);
    ResultRecord {
        hook,
        rc,
        output,
        note,
        cleanup,
        has_merge,
        warnings,
        elapsed_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
    }
}

/// Where the worker files a merge hook's warnings: next to the result file
/// (`worker.sh` derives the same path as `$result.warnings`).
fn warnings_path(result: &Path) -> PathBuf {
    let mut path = result.as_os_str().to_os_string();
    path.push(".warnings");
    PathBuf::from(path)
}

/// Bound on the warnings read from one hook. It only stops a runaway hook, so
/// it is far above what a hook that means to be read would write.
const WARNINGS_MAX_BYTES: u64 = 64 * 1024;

/// Longest warning line. It has room for a path or a checksum in a sentence.
const WARNING_MAX_BYTES: usize = crate::hook_warnings::TEXT_MAX_BYTES;

/// The warnings a worker filed for `result`, in the order it gave them.
fn read_warnings(result: &Path) -> Vec<String> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    // No file is the normal case: the hook had nothing to warn about.
    let read = std::fs::File::open(warnings_path(result))
        .and_then(|file| file.take(WARNINGS_MAX_BYTES).read_to_end(&mut bytes));
    if read.is_err() {
        return Vec::new();
    }
    bytes
        .split(|byte| *byte == b'\n')
        .map(warning_line)
        .filter(|line| !line.is_empty())
        .collect()
}

/// One warning as a single line, without the `warning:` that many hooks write
/// themselves, because the update puts its own in front.
fn warning_line(text: &[u8]) -> String {
    let text = crate::redact::credentials(&String::from_utf8_lossy(text));
    let line = crate::update_status::clean_field(&text, WARNING_MAX_BYTES);
    match line.strip_prefix("warning:") {
        Some(rest) => rest.trim_start().to_string(),
        None => line,
    }
}

/// The failure note and teardown report of one finished worker. `read_note`
/// reads the worker's failure note and runs only when one could apply.
fn worker_reports(
    rc: i32,
    cleanup: Option<&crate::hook_worker::IncompleteCleanup>,
    read_note: impl FnOnce() -> Option<crate::doctor_orchestrator::FailureNote>,
) -> (Option<Vec<u8>>, Option<Teardown>) {
    let Some(cleanup) = cleanup else {
        // A note whose status differs from the exit status is about some
        // other failure the hook survived, so it would blame the wrong line.
        let note = (rc != 0)
            .then(read_note)
            .flatten()
            .filter(|note| note.status == rc)
            .map(|note| note.detail());
        return (note, None);
    };
    // An incomplete teardown forces the worker's rc to 1, so a note is
    // matched against the hook's own observed exit instead. A hook that
    // exited 0 cannot have failed on a line.
    let note = read_note()
        .filter(|note| {
            note.status != 0 && crate::hook_worker::note_describes_exit(cleanup.exit(), note.status)
        })
        .map(|note| note.detail());
    let hook_failed = crate::hook_worker::hook_failed(cleanup.exit(), note.is_some());
    let teardown = Teardown {
        detail: cleanup.detail().into_bytes(),
        hook_failed,
    };
    (note, Some(teardown))
}

/// Wait for one FIFO-window worker's record, redrawing the live
/// line on whole seconds while stalled. A dropped sender means its
/// worker panicked: synthesize the same rc=1 record an explicitly
/// joined panic maps to. The join is always consumed (after a
/// receive the worker already finished, so it blocks only for
/// thread exit), which keeps panics reading as records rather than
/// propagating out of the scope exactly like today.
fn wait_for_worker(
    rx: &Receiver<ResultRecord>,
    worker: std::thread::ScopedJoinHandle<'_, ()>,
    hook: Hook,
    beat: &mut Heartbeat,
    stage: &mut crate::progress_ui::Stage,
    out: &mut dyn std::io::Write,
) -> ResultRecord {
    loop {
        match rx.recv_timeout(crate::progress_ui::HEARTBEAT_POLL_INTERVAL) {
            Ok(record) => {
                drop(worker.join());
                return record;
            }
            Err(RecvTimeoutError::Timeout) => {
                let now = crate::update_engine::now_secs();
                if beat.poll(now) {
                    let _ = out.write_all(&stage.tick(now));
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                drop(worker.join());
                return ResultRecord {
                    hook,
                    rc: 1,
                    output: Vec::new(),
                    note: None,
                    cleanup: None,
                    has_merge: false,
                    warnings: Vec::new(),
                    elapsed_ms: 0,
                };
            }
        }
    }
}

/// Run one parallel batch with a fixed ceiling, then return records in the
/// declaration order they were launched. The batch always joins before its
/// caller can pass a `.serial.sh` barrier.
fn run_batch(
    inputs: &RunInputs<'_>,
    hooks: &[Hook],
    state: &mut BatchState<'_>,
    stage: &mut crate::progress_ui::Stage,
    out: &mut dyn std::io::Write,
) -> Vec<ResultRecord> {
    let mut beat = Heartbeat::new(
        crate::update_engine::now_secs(),
        crate::progress_ui::HEARTBEAT_INTERVAL_SECS,
    );
    for hook in hooks {
        state.merge_index += 1;
        let label = label_from_script(&hook.key);
        if counted_ui(inputs.ui_total) {
            let detail = hook_progress_detail(
                label.as_bytes(),
                i64::try_from(state.merge_index).unwrap_or(i64::MAX),
                i64::try_from(state.total).unwrap_or(i64::MAX),
                inputs.verbose,
                inputs.bar_width,
                inputs.ascii,
                inputs.multibyte,
            );
            let now = crate::update_engine::now_secs();
            let rendered = stage.update(&detail, now, inputs.verbose.then_some("1"));
            let _ = out.write_all(&rendered);
            if !rendered.is_empty() {
                beat.noted(now);
            }
        }
    }
    let jobs = parallel_jobs(
        inputs.merge_jobs.unwrap_or_default(),
        inputs.update_jobs.unwrap_or_default(),
    )
    .parse::<usize>()
    .unwrap_or(1);
    let mut records = Vec::with_capacity(hooks.len());
    let root = state.root;
    let overlays = state.overlays;
    let first_index = state.merge_index - hooks.len();
    // Hook trust validation probes overlay checkouts with Git inside each
    // worker; the host-Git binding is thread-local, so carry it across.
    let host_git = crate::init_client_identity::carry_host_git();
    std::thread::scope(|scope| {
        // The shell never retains more PIDs than there are hooks. Do not let a
        // user-controlled but valid numeric job limit reserve unrelated memory.
        let mut workers = VecDeque::with_capacity(hooks.len().min(jobs.max(1)));
        for (index, hook) in hooks.iter().cloned().enumerate() {
            let index = first_index + index + 1;
            let panic_hook = hook.clone();
            let (completion_tx, completion_rx) = std::sync::mpsc::channel::<ResultRecord>();
            workers.push_back((
                panic_hook,
                completion_rx,
                scope.spawn({
                    let host_git = host_git.clone();
                    move || {
                        let _host_git = host_git.bind();
                        let record = run_one(inputs, hook, index, root, overlays);
                        let _ = completion_tx.send(record);
                    }
                }),
            ));
            // Bash waits for the oldest in-flight worker once the ceiling is
            // reached, then immediately launches the next hook. This is a FIFO
            // window rather than fixed chunks, so a fast oldest worker frees
            // capacity even while a later worker is still running.
            if workers.len() >= jobs.max(1) {
                let (hook, rx, worker) = workers.pop_front().expect("nonempty worker queue");
                records.push(wait_for_worker(&rx, worker, hook, &mut beat, stage, out));
            }
        }
        for (hook, rx, worker) in workers {
            records.push(wait_for_worker(&rx, worker, hook, &mut beat, stage, out))
        }
    });
    records
}

/// Lines of a failed hook's output that the update shows. A hook names its
/// cause near the end, and the failure note and the teardown detail come last.
const FAILURE_TAIL_LINES: usize = 20;

/// The end of a failed hook's output, and how many lines come before it.
fn shorten(shown: &[u8]) -> (usize, &[u8]) {
    let mut lines: Vec<&[u8]> = shown.split_inclusive(|byte| *byte == b'\n').collect();
    let hidden = lines.len().saturating_sub(FAILURE_TAIL_LINES);
    let skipped: usize = lines.drain(..hidden).map(<[u8]>::len).sum();
    (hidden, &shown[skipped..])
}

fn replay(
    records: Vec<ResultRecord>,
    inputs: &RunInputs<'_>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
    failures: &mut Vec<(String, String)>,
    warnings: &mut Vec<(String, String)>,
) -> (i64, i64) {
    let mut merged = 0;
    let mut failed = 0;
    for record in records {
        // `_run_merge_hook_batch` tallies the worker exit record even when
        // `_print_merge_capture` classifies the hook as not-run. A sourced
        // helper without `merge()` therefore fails the aggregate stage while
        // remaining absent from the merged count and per-hook rendering.
        if record.rc != 0 {
            failed += 1;
            failures.push((
                record.hook.key.to_string_lossy().into_owned(),
                record.failure_detail(),
            ));
        }
        if !record.has_merge {
            // Not a merge, so it gets no row, but what it left running keeps
            // the run from ending well, and nothing else would say so.
            if let Some(cleanup) = &record.cleanup {
                let key = record.hook.key.to_string_lossy();
                let detail = String::from_utf8_lossy(&cleanup.detail);
                inputs.log.warn(err, &format!("  warning: {key}: {detail}"));
            }
            continue;
        }
        merged += 1;
        if record.rc == 0 {
            let key = record.hook.key.to_string_lossy();
            let given = record.warnings.iter().cloned();
            warnings.extend(given.map(|warning| (key.clone().into_owned(), warning)));
        }
        let shown = record.shown_output();
        if inputs.verbose && !inputs.quiet {
            // The row names the hook; everything the hook printed follows as
            // its detail lines. A first line was the row title before, so a
            // hook that opened with a diagnostic left the row unnamed. A
            // first line that is the hook's own title still names the row,
            // so it is not repeated below it.
            let (first, rest) = result_label_bytes(&record.hook.key, &shown);
            let key = label_from_script(&record.hook.key).as_bytes().to_vec();
            let (name, title) = if names_hook(&first, &key) {
                (first, None)
            } else {
                (key, Some(first))
            };
            let mut details = Vec::with_capacity(rest.len() + 1);
            details.extend(title.filter(|first| *first != name));
            details.extend(rest);
            let (rendered, _) = render_result(
                inputs.palette,
                false,
                false,
                if record.rc == 0 { b"ok" } else { b"warning" },
                &name,
                record.elapsed_ms,
                &details,
                inputs.multibyte,
            );
            let _ = out.write_all(&rendered);
        } else if record.rc != 0 {
            // A hook stopped by Ctrl-C did not fail on its own, and one
            // whose teardown could not finish may not have failed at all.
            let outcome = if crate::cleanup::received_signal().is_some() {
                "interrupted"
            } else if record.only_cleanup_failed() {
                crate::hook_worker::CLEANUP_INCOMPLETE
            } else {
                "failed"
            };
            if !shown.is_empty() {
                inputs.log.warn(
                    err,
                    &format!("  {} output:", record.hook.key.to_string_lossy()),
                );
                let state_home = inputs.runtime.state_home();
                let (hidden, tail) = if inputs.stderr_terminal {
                    shorten(&shown)
                } else {
                    (0, &shown[..])
                };
                let saved = (hidden > 0)
                    .then(|| {
                        crate::update_status::save_hook_output(state_home, &record.hook.key, &shown)
                    })
                    .flatten();
                // Without a file to look into, hiding lines would lose them.
                let tail = match saved {
                    Some(path) => {
                        let _ =
                            writeln!(err, "    ... {hidden} earlier lines in {}", path.display());
                        tail
                    }
                    None => &shown[..],
                };
                for line in tail.split_inclusive(|byte| *byte == b'\n') {
                    let _ = err.write_all(b"    ");
                    let _ = err.write_all(line);
                }
                inputs.log.warn(err, &format!("  warning: merge {outcome}"));
            } else {
                inputs.log.warn(
                    err,
                    &format!(
                        "  warning: merge {outcome}: {}",
                        record.hook.key.to_string_lossy()
                    ),
                );
            }
        } else if !inputs.quiet {
            // The hook did its work, but it warned for somebody to read, and
            // the rest of its output is dropped here.
            let key = record.hook.key.to_string_lossy();
            for warning in &record.warnings {
                inputs
                    .log
                    .warn(err, &format!("  warning: {key}: {warning}"));
            }
        }
    }
    (merged, failed)
}

/// `_run_merges` natively: discover trusted hooks, execute bounded parallel
/// batches with serial barriers, replay captures by declaration order, and
/// close the one update `Configs` stage.
pub(crate) fn run(
    inputs: &RunInputs<'_>,
    stage: &mut crate::progress_ui::Stage,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Outcome {
    crate::update_status::clear_hook_output(inputs.runtime.state_home());
    let hooks = match discover(inputs) {
        Ok(hooks) => hooks,
        Err(error) => {
            let _ = writeln!(err, "{}", error.0);
            inputs
                .log
                .warn(err, "  warning: merge-hook discovery failed");
            return Outcome::status(1);
        }
    };
    if hooks.is_empty() {
        let _ = out.write_all(&stage.start(
            b"Configs",
            Some(b"checking config hooks"),
            crate::update_engine::now_secs(),
            None,
        ));
        let _ = out.write_all(&stage.finish(
            b"ok",
            b"no config hooks",
            crate::update_engine::now_secs(),
        ));
        return Outcome {
            warnings: Some(Vec::new()),
            ..Outcome::status(0)
        };
    }
    let _ = out.write_all(&stage.start(
        b"Configs",
        Some(b"running config hooks"),
        crate::update_engine::now_secs(),
        None,
    ));
    let Some(root) = scratch(inputs.tmp) else {
        inputs.log.warn(
            err,
            "  warning: could not allocate merge-hook scratch storage",
        );
        let _ = out.write_all(&stage.finish(
            b"warning",
            warning_summary(0, i64::try_from(hooks.len()).unwrap_or(i64::MAX)).as_bytes(),
            crate::update_engine::now_secs(),
        ));
        return Outcome::status(1);
    };
    // Resolve once before parallel launch so a shared capability failure is
    // reported once rather than being duplicated or hidden by per-hook result
    // files that cannot contain a `merge()` record. Scratch stays first to
    // preserve the shell coordinator's failure precedence.
    if let Err(error) = inputs.runtime.bash() {
        let _ = std::fs::remove_dir_all(&root);
        let _ = err.write_all(&inputs.runtime.bash_error_line_once(&error));
        let _ = out.write_all(&stage.finish(
            b"warning",
            warning_summary(0, i64::try_from(hooks.len()).unwrap_or(i64::MAX)).as_bytes(),
            crate::update_engine::now_secs(),
        ));
        return Outcome::status(1);
    }
    let mut merged = 0;
    let mut failed = 0;
    let mut hook_failures = Vec::new();
    let mut hook_warnings = Vec::new();
    // Overlay records are immutable hook context; encode them once for every
    // worker rather than allocating the same byte vectors per hook.
    let overlays: Vec<Vec<u8>> = inputs
        .overlays
        .iter()
        .map(|record| record.as_bytes().to_vec())
        .collect();
    let mut state = BatchState {
        root: &root,
        merge_index: 0,
        total: hooks.len(),
        overlays: &overlays,
    };
    let mut batch = Vec::new();
    for hook in hooks {
        if is_serial_os(&hook.script) {
            let (completed, failures) = replay(
                run_batch(inputs, &batch, &mut state, stage, out),
                inputs,
                out,
                err,
                &mut hook_failures,
                &mut hook_warnings,
            );
            merged += completed;
            failed += failures;
            batch.clear();
            let (completed, failures) = replay(
                run_batch(inputs, &[hook], &mut state, stage, out),
                inputs,
                out,
                err,
                &mut hook_failures,
                &mut hook_warnings,
            );
            merged += completed;
            failed += failures;
        } else {
            batch.push(hook);
        }
    }
    let (completed, failures) = replay(
        run_batch(inputs, &batch, &mut state, stage, out),
        inputs,
        out,
        err,
        &mut hook_failures,
        &mut hook_warnings,
    );
    merged += completed;
    failed += failures;
    let _ = std::fs::remove_dir_all(root);
    let detail = if failed > 0 {
        warning_summary(merged, failed)
    } else if merged > 0 {
        summary(merged)
    } else {
        "no config changes".to_string()
    };
    let _ = out.write_all(&stage.finish(
        if failed > 0 { b"warning" } else { b"ok" },
        detail.as_bytes(),
        crate::update_engine::now_secs(),
    ));
    Outcome {
        status: if failed == 0 { 0 } else { 1 },
        failures: hook_failures,
        warnings: Some(hook_warnings),
    }
}

fn is_serial_os(script: &Path) -> bool {
    script
        .file_name()
        .is_some_and(|name| name.as_bytes().ends_with(b".serial.sh"))
}

#[cfg(test)]
mod tests {
    use super::{
        Heartbeat, Hook, ResultRecord, RunInputs, counted_ui, is_serial_os, result_label_bytes,
        run, scratch, trim_bytes, wait_for_worker,
    };
    use dot_test_support::TempDir;
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn trim_strips_only_shell_space_at_both_ends() {
        for (input, expected) in [
            (b"  padded  ".as_slice(), b"padded".as_slice()),
            (b"\t\ttabs\n", b"tabs"),
            (b"", b""),
            (b"   ", b""),
            (b"\x0b\x0cvt-ff\r", b"vt-ff"),
            (b"no-pad", b"no-pad"),
            (b"inner  space", b"inner  space"),
            (b"line\nbreak", b"line\nbreak"),
            ("\u{a0}nbsp\u{a0}".as_bytes(), "\u{a0}nbsp\u{a0}".as_bytes()),
        ] {
            assert_eq!(trim_bytes(input), expected, "trim {input:?}");
        }
    }

    #[test]
    fn serial_barrier_is_the_exact_file_name_suffix() {
        for (script, expected) in [
            ("10-a.serial.sh", true),
            ("/hooks/10-a.serial.sh", true),
            ("10-a.sh", false),
            (".serial.sh", true),
            ("serial.sh", false),
            ("10-a.SERIAL.SH", false),
            ("x.serial.sh.bak", false),
        ] {
            assert_eq!(
                is_serial_os(std::path::Path::new(script)),
                expected,
                "serial barrier {script:?}"
            );
        }
    }

    #[test]
    fn result_label_takes_the_first_trimmed_line_or_the_script_stem() {
        type Case<'a> = (&'a str, &'a [u8], &'a [u8], &'a [&'a [u8]]);
        let cases: &[Case<'_>] = &[
            (
                "10-foo.sh",
                b"Friendly Name\nsecond line\nthird\n",
                b"Friendly Name",
                &[b"second line", b"third"],
            ),
            (
                "02_ssh.serial.sh",
                b"\n  \nSpaced Label  \n  detail one\n\n",
                b"Spaced Label",
                &[b"detail one"],
            ),
            ("plain.sh", b"", b"plain", &[]),
            ("10-UPPER.sh", b"   \t  \n", b"UPPER", &[]),
            ("noext", b"only\n", b"only", &[]),
            (
                "a.sh",
                b"line without trailing newline",
                b"line without trailing newline",
                &[],
            ),
            ("b.sh", b"l1\r\nl2\r\n", b"l1", &[b"l2"]),
            (
                "c.sh",
                "h\u{fc}\u{fc}ks target\n detail \n".as_bytes(),
                "h\u{fc}\u{fc}ks target".as_bytes(),
                &[b"detail"],
            ),
            ("d.sh", b"bad\xff\x00label\n", b"bad\xfflabel", &[]),
        ];
        for &(script, log, label, details) in cases {
            let (got_label, got_details) = result_label_bytes(script.as_ref(), log);
            assert_eq!(got_label, label, "label {script:?}");
            assert_eq!(got_details, details, "details {script:?}");
        }
    }

    #[test]
    fn scratch_is_private_and_refuses_a_non_directory_root() {
        let scope = TempDir::new("merge-scratch").expect("fixture");
        let allocated = scratch(scope.path()).expect("private scratch");
        assert_eq!(
            std::fs::metadata(&allocated)
                .expect("scratch metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let blocked = scope.path().join("blocked");
        std::fs::write(&blocked, b"not a directory\n").expect("blocked root");
        assert!(scratch(&blocked).is_none());
        assert_eq!(std::fs::read(&blocked).unwrap(), b"not a directory\n");
    }

    #[test]
    fn hook_progress_renders_only_for_counted_ui() {
        for (raw, expected) in [
            (None, false),
            (Some(""), false),
            (Some("0"), false),
            (Some("-1"), false),
            (Some("nope"), false),
            (Some("1"), true),
            (Some("5"), true),
        ] {
            assert_eq!(counted_ui(raw), expected, "counted_ui({raw:?})");
        }
    }

    #[test]
    fn verbose_rows_name_the_hook_and_keep_its_lines() {
        // The hook's first output line used to be the row title, so a hook
        // that opened with a diagnostic left its row unnamed.
        let scope = TempDir::new("merge-verbose-names").expect("fixture");
        let env = BTreeMap::from([
            (OsString::from("HOME"), scope.path().as_os_str().to_owned()),
            (
                OsString::from("DOT_SOURCE_ROOT"),
                OsString::from(env!("CARGO_MANIFEST_DIR")),
            ),
        ]);
        let runtime = crate::app::Runtime::from_env(&env, scope.path()).expect("runtime");
        let palette = crate::progress_ui::Palette::empty();
        let log = crate::log::Log::new(false, false);
        let inputs = RunInputs {
            runtime: &runtime,
            update_lock_token: None,
            extension_inputs: crate::extension_trust::Inputs {
                euid: 0,
                home: String::new(),
                extensions_dir: String::new(),
                manifest: String::new(),
            },
            extensions_enabled: true,
            overlays: &[],
            tmp: scope.path(),
            update_jobs: None,
            merge_jobs: None,
            verbose: true,
            quiet: false,
            force: false,
            palette: &palette,
            multibyte: false,
            ascii: true,
            ui_total: Some("1"),
            bar_width: "8",
            log: &log,
            stderr_terminal: true,
        };
        let record = |key: &str, output: &[u8]| ResultRecord {
            hook: Hook {
                key: OsString::from(key),
                script: std::path::PathBuf::from(format!("{key}.sh")),
            },
            rc: 0,
            output: output.to_vec(),
            note: None,
            cleanup: None,
            has_merge: true,
            warnings: Vec::new(),
            elapsed_ms: 7,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut failures = Vec::new();
        super::replay(
            vec![
                record("10-cron", b"warning: stale entry\nkept 3 jobs\n"),
                record("20-git", b"git\nmerged\n"),
            ],
            &inputs,
            &mut out,
            &mut err,
            &mut failures,
            &mut Vec::new(),
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "  ok       cron                         7ms\n\
             \x20   warning: stale entry\n\
             \x20   kept 3 jobs\n\
             \x20 ok       git                          7ms\n\
             \x20   merged\n"
        );
    }

    #[test]
    fn failure_note_renders_under_the_hook_and_fills_silent_details() {
        // A silent failure (a bare `|| return 1`) shows only the note, which
        // also becomes its recorded detail; a hook that warned before failing
        // keeps its own warning as the detail, with the note rendered after;
        // a hook that printed only its title records the note too.
        let scope = TempDir::new("merge-failure-note").expect("fixture");
        let env = BTreeMap::from([
            (OsString::from("HOME"), scope.path().as_os_str().to_owned()),
            (
                OsString::from("DOT_SOURCE_ROOT"),
                OsString::from(env!("CARGO_MANIFEST_DIR")),
            ),
        ]);
        let runtime = crate::app::Runtime::from_env(&env, scope.path()).expect("runtime");
        let palette = crate::progress_ui::Palette::empty();
        let log = crate::log::Log::new(false, false);
        let inputs = RunInputs {
            runtime: &runtime,
            update_lock_token: None,
            extension_inputs: crate::extension_trust::Inputs {
                euid: 0,
                home: String::new(),
                extensions_dir: String::new(),
                manifest: String::new(),
            },
            extensions_enabled: true,
            overlays: &[],
            tmp: scope.path(),
            update_jobs: None,
            merge_jobs: None,
            verbose: false,
            quiet: false,
            force: false,
            palette: &palette,
            multibyte: false,
            ascii: true,
            ui_total: Some("1"),
            bar_width: "8",
            log: &log,
            stderr_terminal: true,
        };
        let failed = |key: &str, output: &[u8], note: &[u8]| ResultRecord {
            hook: Hook {
                key: OsString::from(key),
                script: std::path::PathBuf::from(format!("{key}.sh")),
            },
            rc: 1,
            output: output.to_vec(),
            note: Some(note.to_vec()),
            cleanup: None,
            has_merge: true,
            warnings: Vec::new(),
            elapsed_ms: 7,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut failures = Vec::new();
        let counts = super::replay(
            vec![
                failed(
                    "10-quiet",
                    b"",
                    b"exited with status 1 at merge-hooks.d/10-quiet.sh:4: return 1",
                ),
                failed(
                    "20-loud",
                    b"warning: cannot parse settings",
                    b"exited with status 1 at merge-hooks.d/20-loud.sh:9: return 1",
                ),
                failed(
                    "30-sapling",
                    b"Sapling\n",
                    b"exited with status 1 at merge-hooks.d/30-sapling.sh:5: return 1",
                ),
            ],
            &inputs,
            &mut out,
            &mut err,
            &mut failures,
            &mut Vec::new(),
        );
        assert_eq!(counts, (3, 3));
        assert!(out.is_empty());
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "  10-quiet output:\n\
             \x20   exited with status 1 at merge-hooks.d/10-quiet.sh:4: return 1\n\
             \x20 warning: merge failed\n\
             \x20 20-loud output:\n\
             \x20   warning: cannot parse settings\n\
             \x20   exited with status 1 at merge-hooks.d/20-loud.sh:9: return 1\n\
             \x20 warning: merge failed\n\
             \x20 30-sapling output:\n\
             \x20   Sapling\n\
             \x20   exited with status 1 at merge-hooks.d/30-sapling.sh:5: return 1\n\
             \x20 warning: merge failed\n"
        );
        assert_eq!(
            failures,
            vec![
                (
                    "10-quiet".to_string(),
                    "exited with status 1 at merge-hooks.d/10-quiet.sh:4: return 1".to_string()
                ),
                (
                    "20-loud".to_string(),
                    "warning: cannot parse settings".to_string()
                ),
                (
                    "30-sapling".to_string(),
                    "exited with status 1 at merge-hooks.d/30-sapling.sh:5: return 1".to_string()
                ),
            ]
        );
    }

    #[test]
    fn long_output_of_a_failed_hook_is_shortened_and_kept_whole_in_a_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let numbered = |lines: std::ops::RangeInclusive<usize>| {
            lines
                .map(|line| format!("line {line}\n"))
                .collect::<String>()
        };
        let indented = |text: &str| {
            text.lines()
                .map(|line| format!("    {line}\n"))
                .collect::<String>()
        };
        // (lines printed by the hook, state folder usable, on a terminal); the
        // failure note is one more line.
        let whole = |count| format!("{}    the note\n", indented(&numbered(1..=count)));
        for (count, usable, terminal) in [
            (19, true, true),
            (20, true, true),
            (300, true, true),
            (300, false, true),
            (300, true, false),
        ] {
            let scope = TempDir::new("merge-long-output").expect("fixture");
            let state = scope.path().join("state");
            if !usable {
                std::fs::write(&state, "a file, not a folder").expect("fixture");
            }
            let env = BTreeMap::from([
                (OsString::from("HOME"), scope.path().as_os_str().to_owned()),
                (
                    OsString::from("XDG_STATE_HOME"),
                    state.clone().into_os_string(),
                ),
                (
                    OsString::from("DOT_SOURCE_ROOT"),
                    OsString::from(env!("CARGO_MANIFEST_DIR")),
                ),
            ]);
            let runtime = crate::app::Runtime::from_env(&env, scope.path()).expect("runtime");
            let palette = crate::progress_ui::Palette::empty();
            let log = crate::log::Log::new(false, false);
            let inputs = RunInputs {
                runtime: &runtime,
                update_lock_token: None,
                extension_inputs: crate::extension_trust::Inputs {
                    euid: 0,
                    home: String::new(),
                    extensions_dir: String::new(),
                    manifest: String::new(),
                },
                extensions_enabled: true,
                overlays: &[],
                tmp: scope.path(),
                update_jobs: None,
                merge_jobs: None,
                verbose: false,
                quiet: false,
                force: false,
                palette: &palette,
                multibyte: false,
                ascii: true,
                ui_total: Some("1"),
                bar_width: "8",
                log: &log,
                stderr_terminal: terminal,
            };
            let record = ResultRecord {
                hook: Hook {
                    key: OsString::from("10-long"),
                    script: std::path::PathBuf::from("10-long.sh"),
                },
                rc: 1,
                output: numbered(1..=count).into_bytes(),
                note: Some(b"the note".to_vec()),
                cleanup: None,
                has_merge: true,
                warnings: Vec::new(),
                elapsed_ms: 7,
            };
            let mut err = Vec::new();
            super::replay(
                vec![record],
                &inputs,
                &mut Vec::new(),
                &mut err,
                &mut Vec::new(),
                &mut Vec::new(),
            );

            let file = state.join("dot/hook-output/10-long.log");
            let body = if count < super::FAILURE_TAIL_LINES || !usable || !terminal {
                assert!(!file.exists(), "{count} {usable} {terminal}");
                whole(count)
            } else {
                assert_eq!(
                    std::fs::read_to_string(&file).expect("saved output"),
                    format!("{}the note\n", numbered(1..=count))
                );
                let mode = file.metadata().expect("saved output").permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
                let hidden = count + 1 - super::FAILURE_TAIL_LINES;
                format!(
                    "    ... {hidden} earlier lines in {}\n{}    the note\n",
                    file.display(),
                    indented(&numbered(hidden + 1..=count))
                )
            };
            assert_eq!(
                String::from_utf8(err).expect("UTF-8 output"),
                format!("  10-long output:\n{body}  warning: merge failed\n"),
                "{count} {usable} {terminal}"
            );
        }
    }

    #[test]
    fn saved_hook_output_hides_credentials_and_lasts_until_the_next_run() {
        use crate::update_status::{clear_hook_output, save_hook_output};

        let scope = TempDir::new("hook-output").expect("fixture");
        let state = scope.path();
        let folder = state.join("dot/hook-output");
        let hook = std::ffi::OsStr::new("10-a");
        clear_hook_output(state);

        // A link at the place of the file is replaced, not followed.
        let other = state.join("other");
        std::fs::write(&other, "untouched").expect("fixture");
        std::fs::create_dir_all(&folder).expect("fixture");
        std::os::unix::fs::symlink(&other, folder.join("10-a.log")).expect("fixture");
        let path = save_hook_output(state, hook, b"https://u:secret@host/x\n\xff").expect("saved");
        assert_eq!(path, folder.join("10-a.log"));
        assert_eq!(
            std::fs::read_to_string(&path).expect("saved output"),
            "https://***@host/x\n\u{fffd}"
        );
        assert_eq!(
            std::fs::read_to_string(&other).expect("other file"),
            "untouched"
        );

        clear_hook_output(state);
        assert!(!folder.exists());
        assert!(other.exists());

        // Output that cannot be kept is not claimed to be.
        std::fs::create_dir_all(folder.join("10-a.log")).expect("fixture");
        assert_eq!(save_hook_output(state, hook, b"text"), None);
    }

    #[test]
    fn incomplete_cleanup_is_reported_apart_from_a_failed_merge() {
        // A hook that succeeded but left a helper in its session is a
        // distinct outcome: its own row word, and a recorded detail that
        // names the teardown, never the hook's last (successful) line.
        let scope = TempDir::new("merge-cleanup-incomplete").expect("fixture");
        let env = BTreeMap::from([
            (OsString::from("HOME"), scope.path().as_os_str().to_owned()),
            (
                OsString::from("DOT_SOURCE_ROOT"),
                OsString::from(env!("CARGO_MANIFEST_DIR")),
            ),
        ]);
        let runtime = crate::app::Runtime::from_env(&env, scope.path()).expect("runtime");
        let palette = crate::progress_ui::Palette::empty();
        let log = crate::log::Log::new(false, false);
        let inputs = RunInputs {
            runtime: &runtime,
            update_lock_token: None,
            extension_inputs: crate::extension_trust::Inputs {
                euid: 0,
                home: String::new(),
                extensions_dir: String::new(),
                manifest: String::new(),
            },
            extensions_enabled: true,
            overlays: &[],
            tmp: scope.path(),
            update_jobs: None,
            merge_jobs: None,
            verbose: false,
            quiet: false,
            force: false,
            palette: &palette,
            multibyte: false,
            ascii: true,
            ui_total: Some("1"),
            bar_width: "8",
            log: &log,
            stderr_terminal: true,
        };
        let detail = "cleanup incomplete: the hook exited 0, but pid 42 (helper, parent 1) \
                      was left running in the hook's session";
        let failed_detail = "cleanup incomplete: the hook exited 3, and pid 42 (helper, parent \
                             1) was left running in the hook's session";
        let note = "exited with status 3 at merge-hooks.d/30-ssh.sh:4: return 3";
        let record = |key: &str, output: &[u8], note: Option<&str>, teardown: &str| ResultRecord {
            hook: Hook {
                key: OsString::from(key),
                script: std::path::PathBuf::from(format!("{key}.sh")),
            },
            rc: 1,
            output: output.to_vec(),
            note: note.map(|note| note.as_bytes().to_vec()),
            cleanup: Some(super::Teardown {
                detail: teardown.as_bytes().to_vec(),
                hook_failed: note.is_some(),
            }),
            has_merge: true,
            warnings: Vec::new(),
            elapsed_ms: 7,
        };
        // A file that ended before it defined a merge has no row.
        let mut without_merge = record("40-early", b"noise\n", None, detail);
        without_merge.has_merge = false;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut failures = Vec::new();
        let counts = super::replay(
            vec![
                record("10-git", b"", None, detail),
                record("20-ignore", b"wrote ignore\n", None, detail),
                // A hook that failed on its own still says `failed` and
                // keeps the line that stopped it, ahead of the teardown.
                record("30-ssh", b"", Some(note), failed_detail),
                without_merge,
            ],
            &inputs,
            &mut out,
            &mut err,
            &mut failures,
            &mut Vec::new(),
        );
        assert_eq!(counts, (3, 4));
        assert!(out.is_empty());
        assert_eq!(
            String::from_utf8(err).unwrap(),
            format!(
                "  10-git output:\n\
                 \x20   {detail}\n\
                 \x20 warning: merge cleanup incomplete\n\
                 \x20 20-ignore output:\n\
                 \x20   wrote ignore\n\
                 \x20   {detail}\n\
                 \x20 warning: merge cleanup incomplete\n\
                 \x20 30-ssh output:\n\
                 \x20   {note}\n\
                 \x20   {failed_detail}\n\
                 \x20 warning: merge failed\n\
                 \x20 warning: 40-early: {detail}\n"
            )
        );
        assert_eq!(
            failures,
            vec![
                ("10-git".to_string(), detail.to_string()),
                ("20-ignore".to_string(), detail.to_string()),
                ("30-ssh".to_string(), note.to_string()),
                ("40-early".to_string(), detail.to_string()),
            ]
        );
    }

    fn note(status: i32) -> crate::doctor_orchestrator::FailureNote {
        crate::doctor_orchestrator::FailureNote {
            status,
            loading: false,
            location: b"merge-hooks.d/10-a.sh:4".to_vec(),
            command: format!("return {status}").into_bytes(),
        }
    }

    #[test]
    fn worker_reports_keep_a_failed_hooks_note_beside_its_teardown() {
        let survivor = crate::cleanup::Survivor {
            pid: 42,
            parent: 1,
            name: Some("helper".into()),
        };
        let cleanup =
            |exit| crate::hook_worker::IncompleteCleanup::new(exit, vec![survivor.clone()]);

        // The hook succeeded: only the teardown is reported, and a stray note
        // cannot blame a line.
        let (shown, teardown) = super::worker_reports(1, Some(&cleanup(Some(0))), || Some(note(3)));
        assert_eq!(shown, None);
        assert!(!teardown.expect("teardown").hook_failed);

        // The hook failed with status 3: the worker forced rc 1, yet its
        // note for status 3 is this run's and is kept.
        let (shown, teardown) = super::worker_reports(1, Some(&cleanup(Some(3))), || Some(note(3)));
        assert_eq!(shown, Some(note(3).detail()));
        let teardown = teardown.expect("teardown");
        assert!(teardown.hook_failed);
        assert!(
            String::from_utf8(teardown.detail)
                .unwrap()
                .starts_with("cleanup incomplete: the hook exited 3, and pid 42")
        );

        // A note for some other status is about a failure the hook survived.
        let (shown, teardown) = super::worker_reports(1, Some(&cleanup(Some(3))), || Some(note(5)));
        assert_eq!(shown, None);
        assert!(teardown.expect("teardown").hook_failed);

        // With no observed exit, a note is what proves the hook failed.
        let (shown, teardown) = super::worker_reports(1, Some(&cleanup(None)), || Some(note(5)));
        assert_eq!(shown, Some(note(5).detail()));
        assert!(teardown.expect("teardown").hook_failed);
        let (shown, teardown) = super::worker_reports(1, Some(&cleanup(None)), || None);
        assert_eq!(shown, None);
        assert!(!teardown.expect("teardown").hook_failed);
    }

    #[test]
    fn failed_title_only_hook_records_its_teardown_not_its_title() {
        // A hook that failed without a note and printed only its title
        // records the teardown detail, which says more than `Git`.
        let detail = "cleanup incomplete: the hook exited 3, and pid 42 (helper, parent 1) was \
                      left running in the hook's session";
        let record = |output: &[u8]| ResultRecord {
            hook: Hook {
                key: OsString::from("git"),
                script: std::path::PathBuf::from("git.sh"),
            },
            rc: 1,
            output: output.to_vec(),
            note: None,
            cleanup: Some(super::Teardown {
                detail: detail.as_bytes().to_vec(),
                hook_failed: true,
            }),
            has_merge: true,
            warnings: Vec::new(),
            elapsed_ms: 7,
        };
        assert_eq!(record(b"Git\n").failure_detail(), detail);
        // A hook that warned before failing keeps its own warning.
        assert_eq!(
            record(b"Git\nwarning: cannot parse settings\n").failure_detail(),
            "warning: cannot parse settings"
        );
    }

    #[test]
    fn worker_reports_without_teardown_match_notes_to_the_exit() {
        let (shown, teardown) = super::worker_reports(3, None, || Some(note(3)));
        assert_eq!((shown, teardown.is_none()), (Some(note(3).detail()), true));
        let (shown, _) = super::worker_reports(3, None, || Some(note(5)));
        assert_eq!(shown, None);
        // A successful hook never reads a note.
        let (shown, _) = super::worker_reports(0, None, || panic!("must not read a note"));
        assert_eq!(shown, None);
    }

    #[test]
    fn real_hook_titles_name_their_rows() {
        // The first `dot_hook_log` line of every titled hook in the public
        // dotfiles repositories (base, dev, nvim, personal overlays), plus
        // stand-ins of the same shape for private ones. The release before
        // #252 named each of these rows by its title, so none may fall back
        // to the key with the title repeated below it.
        for (key, title) in [
            ("agent-rules", "Agent rules"),
            ("cron", "cron"),
            ("ignore", "Ignore"),
            ("iterm2", "iTerm2"),
            ("karabiner", "Karabiner"),
            ("ssh", "SSH"),
            ("sshd", "SSHD"),
            ("tmux", "tmux"),
            ("wezterm", "WezTerm"),
            ("zz-codex-trust", "Codex trust"),
            ("claude", "Claude Code"),
            ("gemini", "Gemini CLI"),
            ("gh", "GitHub CLI"),
            ("git", "Git"),
            ("grok-config", "Grok config"),
            ("grok", "Grok"),
            ("hive-memory", "Hive Memory"),
            ("mise", "mise"),
            ("muse", "Muse Code"),
            ("opencode", "OpenCode"),
            ("sapling", "Sapling"),
            ("vscode", "VS Code"),
            ("nvim", "Neovim"),
            ("opencode-settings", "OpenCode settings"),
            ("pm", "PackMan CLI"),
            ("git-home", "Git (home config)"),
            ("sync", "sync systemd"),
            ("llms", "LLMs"),
            ("zz-widget", "Widget"),
            ("10-widget", "Widget"),
        ] {
            assert!(
                super::names_hook(title.as_bytes(), key.as_bytes()),
                "{key}: {title}"
            );
        }
        // Diagnostics and status lines stay details under the hook key, and
        // a lone trailing word (`settings`) does not hide which hook ran.
        for (key, line) in [
            ("tmux", "tmux: merge skipped"),
            ("tmux", "warning: tmux merge skipped"),
            ("opencode-settings", "settings"),
            ("zz-codex-trust", "trust"),
            ("grok-rc", "Grok installer block removed from ~/.bashrc"),
            ("gh", "go fetch the token again"),
            ("nvim", "plugins synced"),
        ] {
            assert!(
                !super::names_hook(line.as_bytes(), key.as_bytes()),
                "{key}: {line}"
            );
        }
    }

    #[test]
    fn hook_titles_name_their_own_row() {
        // Hooks open with a title line (`dot_hook_log "  Agent rules"`). The
        // row is named after the hook, so the title must become that name
        // instead of repeating as the row's first detail line, while a first
        // line that is a diagnostic stays a detail under the hook's key.
        assert!(super::names_hook(b"Agent rules", b"agent-rules"));
        assert!(super::names_hook(b"Codex trust", b"zz-codex-trust"));
        assert!(super::names_hook(b"SSHD", b"sshd"));
        assert!(super::names_hook(b"WezTerm", b"wezterm"));
        assert!(!super::names_hook(b"warning: tmux merge skipped", b"tmux"));
        assert!(!super::names_hook(b"trust me", b"zz-codex-trust"));
        assert!(!super::names_hook(b"", b"git"));
        assert!(!super::names_hook(b"--", b"git"));

        let scope = TempDir::new("merge-verbose-titles").expect("fixture");
        let env = BTreeMap::from([
            (OsString::from("HOME"), scope.path().as_os_str().to_owned()),
            (
                OsString::from("DOT_SOURCE_ROOT"),
                OsString::from(env!("CARGO_MANIFEST_DIR")),
            ),
        ]);
        let runtime = crate::app::Runtime::from_env(&env, scope.path()).expect("runtime");
        let palette = crate::progress_ui::Palette::empty();
        let log = crate::log::Log::new(false, false);
        let inputs = RunInputs {
            runtime: &runtime,
            update_lock_token: None,
            extension_inputs: crate::extension_trust::Inputs {
                euid: 0,
                home: String::new(),
                extensions_dir: String::new(),
                manifest: String::new(),
            },
            extensions_enabled: true,
            overlays: &[],
            tmp: scope.path(),
            update_jobs: None,
            merge_jobs: None,
            verbose: true,
            quiet: false,
            force: false,
            palette: &palette,
            multibyte: false,
            ascii: true,
            ui_total: Some("1"),
            bar_width: "8",
            log: &log,
            stderr_terminal: true,
        };
        let record = |key: &str, output: &[u8]| ResultRecord {
            hook: Hook {
                key: OsString::from(key),
                script: std::path::PathBuf::from(format!("{key}.sh")),
            },
            rc: 0,
            output: output.to_vec(),
            note: None,
            cleanup: None,
            has_merge: true,
            warnings: Vec::new(),
            elapsed_ms: 7,
        };
        let mut out = Vec::new();
        let mut failures = Vec::new();
        super::replay(
            vec![
                record("10-agent-rules", b"  Agent rules\n    linked 3\n"),
                record(
                    "tmux",
                    b"warning: tmux merge skipped: HOME is not the account home\n",
                ),
            ],
            &inputs,
            &mut out,
            &mut Vec::new(),
            &mut failures,
            &mut Vec::new(),
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "  ok       Agent rules                  7ms\n\
             \x20   linked 3\n\
             \x20 ok       tmux                         7ms\n\
             \x20   warning: tmux merge skipped: HOME is not the account home\n"
        );
    }

    #[test]
    fn warnings_are_read_as_clean_single_lines() {
        let scope = TempDir::new("merge-warnings").expect("fixture");
        let result = scope.path().join("001.has_merge");
        assert!(super::read_warnings(&result).is_empty(), "no file");

        let file = super::warnings_path(&result);
        std::fs::write(
            &file,
            b"    warning: \x1b[33mcolored\x1b[0m\n\n  warning:\ntwo\t  words\n\
              https://user:secret@host/x \xff\ncut off",
        )
        .expect("warnings");
        assert_eq!(
            super::read_warnings(&result),
            [
                "colored",
                "two words",
                "https://***@host/x \u{fffd}",
                "cut off"
            ],
        );

        // A long line is cut, and what a runaway hook wrote past the bound is
        // not read.
        let bound = usize::try_from(super::WARNINGS_MAX_BYTES).expect("bound");
        let mut long = vec![b'x'; bound];
        long.extend_from_slice(b"\npast the bound\n");
        std::fs::write(&file, long).expect("long warning");
        let lines = super::read_warnings(&result);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), super::WARNING_MAX_BYTES);
        assert!(lines[0].ends_with('…'));
    }

    #[test]
    fn scratch_failure_precedes_bash_resolution() {
        let scope = TempDir::new("merge-scratch-precedence").expect("fixture");
        let home = scope.path().join("home");
        let extensions = home.join("extensions");
        let hooks = extensions.join("merge-hooks.d");
        std::fs::create_dir_all(&hooks).expect("merge-hook directory");
        for directory in [&home, &extensions, &hooks] {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                .expect("private fixture directory");
        }
        let hook = hooks.join("10-test.sh");
        std::fs::write(&hook, b"merge() { :; }\n").expect("merge hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700))
            .expect("private merge hook");
        let blocked = scope.path().join("blocked-tmp");
        std::fs::write(&blocked, b"not a directory\n").expect("blocked scratch root");

        let missing_bash = scope.path().join("missing-bash");
        let env = BTreeMap::from([
            (OsString::from("HOME"), home.as_os_str().to_owned()),
            (
                OsString::from("DOT_SOURCE_ROOT"),
                OsString::from(env!("CARGO_MANIFEST_DIR")),
            ),
            (
                OsString::from("DOT_BASH"),
                missing_bash.as_os_str().to_owned(),
            ),
        ]);
        let runtime = crate::app::Runtime::from_env(&env, scope.path()).expect("runtime");
        let euid = crate::temp::current_uid().expect("effective uid");
        let extensions_text = extensions.to_str().expect("extensions path").to_string();
        let home_text = home.to_str().expect("home path").to_string();
        let palette = crate::progress_ui::Palette::empty();
        let log = crate::log::Log::new(false, true);
        let mut stage = crate::progress_ui::Stage::begin(
            crate::progress_ui::Palette::empty(),
            "1",
            true,
            false,
            true,
            true,
        );
        let mut out = Vec::new();
        let mut err = Vec::new();
        let inputs = RunInputs {
            runtime: &runtime,
            update_lock_token: None,
            extension_inputs: crate::extension_trust::Inputs {
                euid,
                home: home_text,
                extensions_dir: extensions_text,
                manifest: String::new(),
            },
            extensions_enabled: true,
            overlays: &[],
            tmp: &blocked,
            update_jobs: None,
            merge_jobs: None,
            verbose: false,
            quiet: true,
            force: false,
            palette: &palette,
            multibyte: true,
            ascii: true,
            ui_total: Some("1"),
            bar_width: "8",
            log: &log,
            stderr_terminal: true,
        };

        let outcome = run(&inputs, &mut stage, &mut out, &mut err);

        assert_eq!(outcome.status, 1);
        assert_eq!(
            err,
            b"  warning: could not allocate merge-hook scratch storage\n"
        );
        assert!(
            !err.windows(23)
                .any(|window| window == b"checkout Bash resolver:")
        );
    }

    #[test]
    fn batch_waiter_redraws_while_stalled() {
        // A worker that outlasts the poll quantum must still redraw
        // the live line: interval 0 forces every poll to render, so
        // one 350ms stall (past the 100ms quantum with margin for
        // main-thread scheduling slop between spawn and the first
        // recv, which otherwise collapses the stall below one
        // quantum on loaded runners) proves the wiring without
        // sleeping out a production second. The received record
        // proves the waiter stayed until completion.
        let palette = crate::progress_ui::Palette::empty();
        let mut stage = crate::progress_ui::Stage::begin(palette, "5", false, true, false, true);
        // Heartbeats redraw an opened stage's row.
        let _ = stage.start(b"Configs", None, crate::update_engine::now_secs(), None);
        let mut out = Vec::new();
        let mut beat = Heartbeat::new(crate::update_engine::now_secs(), 0);
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel::<ResultRecord>();
            let hook = Hook {
                key: std::ffi::OsString::from("k"),
                script: std::path::PathBuf::from("s.sh"),
            };
            let worker = scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(350));
                let _ = tx.send(ResultRecord {
                    hook: Hook {
                        key: std::ffi::OsString::from("k"),
                        script: std::path::PathBuf::from("s.sh"),
                    },
                    rc: 0,
                    output: b"done".to_vec(),
                    note: None,
                    cleanup: None,
                    has_merge: true,
                    warnings: Vec::new(),
                    elapsed_ms: 7,
                });
            });
            let record = wait_for_worker(&rx, worker, hook, &mut beat, &mut stage, &mut out);
            assert_eq!(record.rc, 0);
            assert_eq!(record.output, b"done");
            assert!(record.has_merge);
            assert_eq!(record.elapsed_ms, 7);
        });
        assert!(out.contains(&0x1b), "350ms stall drew no heartbeat");
    }

    #[test]
    fn batch_waiter_turns_worker_panic_into_rc1() {
        // Intentional panic: a worker that dies without reporting
        // must read as the same rc=1 record an explicitly joined
        // panic maps to, and the consumed join must keep the panic
        // from propagating out of the scope (propagation would fail
        // this test by panicking it).
        let palette = crate::progress_ui::Palette::empty();
        let mut stage = crate::progress_ui::Stage::begin(palette, "5", false, false, false, true);
        let mut out = Vec::new();
        let mut beat = Heartbeat::new(crate::update_engine::now_secs(), 0);
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel::<ResultRecord>();
            let hook = Hook {
                key: std::ffi::OsString::from("k"),
                script: std::path::PathBuf::from("s.sh"),
            };
            let worker = scope.spawn(move || {
                drop(tx);
                panic!("intentional worker panic");
            });
            let record = wait_for_worker(&rx, worker, hook, &mut beat, &mut stage, &mut out);
            assert_eq!(record.rc, 1);
            assert!(record.output.is_empty());
            assert!(!record.has_merge);
            assert_eq!(record.elapsed_ms, 0);
            assert_eq!(record.hook.key, std::ffi::OsString::from("k"));
        });
        assert!(out.is_empty());
    }

    #[test]
    fn cpu_count_memoizes_successful_getconf() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let probe = |program: &str, _args: &[&str]| {
            calls.set(calls.get() + 1);
            assert_eq!(program, "getconf");
            Some("8".to_string())
        };
        let memo = crate::memo::Memo::new();
        assert_eq!(super::cpu_count_inner(&memo, probe), "8");
        let probe = |program: &str, _args: &[&str]| {
            calls.set(calls.get() + 1);
            assert_eq!(program, "getconf");
            Some("changed".to_string())
        };
        assert_eq!(super::cpu_count_inner(&memo, probe), "8");
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn cpu_count_reprobes_after_failed_getconf() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let memo = crate::memo::Memo::new();
        for _ in 0..2 {
            let result = super::cpu_count_inner(&memo, |program: &str, _args: &[&str]| {
                calls.set(calls.get() + 1);
                match program {
                    "getconf" => None,
                    "uname" => Some("Linux".to_string()),
                    other => panic!("unexpected probe: {other}"),
                }
            });
            assert_eq!(result, "4");
        }
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn cpu_count_caches_the_darwin_fallback_chain() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let memo = crate::memo::Memo::new();
        for _ in 0..2 {
            let result = super::cpu_count_inner(&memo, |program: &str, _args: &[&str]| {
                calls.set(calls.get() + 1);
                match program {
                    "getconf" => Some(String::new()),
                    "uname" => Some("Darwin".to_string()),
                    "sysctl" => Some("10".to_string()),
                    other => panic!("unexpected probe: {other}"),
                }
            });
            assert_eq!(result, "10");
        }
        assert_eq!(calls.get(), 3);
    }
}
