//! `_pull_overlay` (`lib/dot/repos/pull.sh`): the single-overlay pull
//! orchestrator (missing-checkout clone, worktree/origin guards,
//! upstream fetch, generation fast path, candidate validation,
//! parent snapshot, pull with backup retry, mode normalization).
//!
//! The implementation stays MSRV-clean (Rust 1.85): no let-chains, no
//! `Command::envs`. Unlike `_pull_base`, the shell always returns 0
//! here; every outcome rides `REPLY_STATUS`, including the empty
//! status for quiet optional short-circuits.

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

use crate::log::{Log, is_quiet};
use crate::overlays::{effective_url, is_worktree};
use crate::progress_ui::Palette;
use crate::pull_reason::Reason;
use crate::repos_base::Base;
use crate::repos_config::{has_upstream, origin_matches};
use crate::repos_overlays::{DestinationInputs, QuarantineInputs};
use crate::repos_pull::{
    CANDIDATE, FOLDERS, IndexCheck, LOCAL_GENERATION, MOVED, NO_FETCH, NO_UPSTREAM, NOT_NORMALIZED,
    PullRepoInputs, REPEATED, RebaseGuard, StrandedHead, UNABORTED, absolute_git_dir, check_index,
    ended_while_writing, pull_repo, repeated_failure, stranded_head, throttled, unaborted,
};
use crate::repos_pull_clone::{CloneEnd, CloneOverlayInputs, clone_overlay_staged};
use crate::repos_pull_edits::{LocalEdits, settle_interrupted};
use crate::repos_pull_normalize::{normalize_updated_paths, snapshot_updated_path_parents};
use crate::repos_pull_queries::{
    CandidateEnv, accept_current_generation, repo_head, repo_head_is, validate_candidate_tree,
};
use crate::repos_pull_support::{OriginMismatch, origin_mismatch, prepare_overlay_upstream};
use crate::temp::{MoveCache, MoveTool, read_umask};

const NO_CLONE: &str = "git clone failed";
const NO_WORKTREE: &str = "its path exists but is not a Git worktree";

/// `_pull_overlay` outcome status (`REPLY_STATUS`). `Empty` is the
/// shell's `REPLY_STATUS=""`: a quiet optional clone failure, a
/// quiet optional prepare/validation failure, or a quiet optional
/// pull failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullOverlayStatus {
    /// No status word (quiet optional short-circuit).
    Empty,
    /// A missing checkout was cloned.
    Cloned,
    /// No upstream tracks the checkout.
    Skipped,
    /// Skipped, because its upstream cannot be read.
    LostUpstream,
    /// Skipped, because the update would have to touch or carry over local
    /// edits.
    LocalEdits,
    /// An optional overlay that is installed here could not be pulled. The
    /// rest of the client goes on.
    Stuck,
    /// The checkout already matches upstream.
    Current,
    /// The pull moved the checkout.
    Changed,
    /// Anything else went wrong.
    Failed,
}

impl PullOverlayStatus {
    /// The `REPLY_STATUS` word (`""` for [`PullOverlayStatus::Empty`]).
    pub fn as_str(&self) -> &'static str {
        match self {
            PullOverlayStatus::Empty => "",
            PullOverlayStatus::Cloned => "cloned",
            PullOverlayStatus::Skipped => "skipped",
            PullOverlayStatus::LostUpstream => "lost-upstream",
            PullOverlayStatus::LocalEdits => "local-edits",
            PullOverlayStatus::Stuck => "stuck",
            PullOverlayStatus::Current => "current",
            PullOverlayStatus::Changed => "changed",
            PullOverlayStatus::Failed => "failed",
        }
    }
}

/// Outcome of [`pull_overlay`]: the status plus the shell exit code
/// (always 0, like `_pull_overlay`) and the trailing live-line flag
/// for subsequent `_ui_status` rows.
pub struct PullOverlayOutcome {
    /// The `REPLY_STATUS` decision.
    pub status: PullOverlayStatus,
    /// The shell return code (always 0).
    pub rc: i32,
    /// The `_ui_clear_live` flag after the last status row.
    pub live_active: bool,
    /// Why a `Failed` or `Stuck` pull failed (`None` otherwise).
    pub reason: Option<Reason>,
}

/// Inputs for [`pull_overlay`]: the overlay identity, the raw UI
/// flags, the candidate environment, and the pull context shared
/// with [`crate::repos_pull::pull_base`]. Raw `DOT_UI_TOTAL`,
/// `DOT_QUIET`, and `DOT_VERBOSE` spellings ride through so
/// arithmetic failures read exactly like the shell's.
pub struct PullOverlayInputs<'a> {
    /// Overlay name for messages.
    pub name: &'a str,
    /// Checkout path.
    pub path: &'a str,
    /// Configured URL (before `~`/relative resolution).
    pub url: &'a str,
    /// Optional overlay: failures stay quiet and statusless while it has no
    /// links here, and never fail the client once it has.
    pub optional: bool,
    /// Extra git pull arguments after the upstream.
    pub extra_args: &'a [OsString],
    /// Client `$HOME`: effective-URL base and backup parent.
    pub home: &'a str,
    /// `DOT_UI_TOTAL`: counted UI takes status rows when `> 0`.
    pub ui_total: Option<&'a str>,
    /// `DOT_QUIET`: status rows stay silent at arithmetic 1, and
    /// pulls run quiet.
    pub dot_quiet: Option<&'a str>,
    /// `DOT_VERBOSE`: running/changed/ok rows print at arithmetic 1.
    pub dot_verbose: Option<&'a str>,
    /// Palette for `_ui_status` rows.
    pub palette: &'a Palette,
    /// The `_ui_clear_live` flag on entry.
    pub live_active: bool,
    /// Multibyte cell widths for `_ui_status` rows.
    pub multibyte: bool,
    /// Candidate validation environment.
    pub candidate: &'a CandidateEnv,
    /// Base checkout for the installed-link restore walk.
    pub base: &'a Base,
    /// Quarantine support (`None` backs everything as user data).
    pub quarantine: Option<QuarantineInputs>,
    /// Overlay records (`OVERLAYS`) for the restore walk.
    pub overlays: &'a [String],
    /// Reserved-roots environment for destination resolution.
    pub dest: &'a DestinationInputs,
    /// Selected manifest (`$DOT_OVERLAY_MANIFEST`).
    pub manifest: &'a str,
    /// Legacy manifest (`$DOT_OVERLAY_LEGACY_MANIFEST`).
    pub legacy_manifest: &'a str,
    /// Caller uid for the private record writer.
    pub euid: u32,
    /// Sanitized Git source root for fingerprints.
    pub source_root: &'a Path,
    /// Base for the legacy-hash throwaway repository.
    pub tmp: &'a Path,
    /// Probed move tool for the restore walk.
    pub tool: &'a MoveTool,
    /// Logger for headers and warnings.
    pub log: &'a Log,
    /// Probes started for this update ([`crate::repos_prefetch`]).
    pub prefetch: Option<&'a crate::repos_prefetch::Prefetch>,
}

/// One `_ui_status` row to `out`, returning the next live flag.
fn ui_row(
    palette: &Palette,
    quiet: bool,
    live_active: bool,
    multibyte: bool,
    status: &str,
    detail: &str,
    out: &mut dyn Write,
) -> bool {
    let (bytes, live_active) = crate::progress_ui::status(
        palette,
        quiet,
        live_active,
        status.as_bytes(),
        detail.as_bytes(),
        multibyte,
    );
    let _ = out.write_all(&bytes);
    live_active
}

/// A warning as a counted-UI row (silent under `DOT_QUIET`, like
/// every row) or, without the counted UI, a plain warning line.
/// Returns the next live flag.
fn warn_row(
    inputs: &PullOverlayInputs<'_>,
    quiet: bool,
    counted: bool,
    live_active: bool,
    detail: &str,
    out: &mut dyn Write,
    warnings: &mut dyn Write,
) -> bool {
    if counted {
        return ui_row(
            inputs.palette,
            quiet,
            live_active,
            inputs.multibyte,
            "warning",
            detail,
            out,
        );
    }
    inputs.log.warn(warnings, &format!("  warning: {detail}"));
    live_active
}

/// Say which edits keep the overlay from being pulled. Returns the next live
/// flag. Cron hides every row, and nothing else tells it, so it gets the plain
/// line. An optional overlay does too: this is local state, not access.
#[allow(clippy::too_many_arguments)]
fn warn_edits(
    inputs: &PullOverlayInputs<'_>,
    quiet: bool,
    counted: bool,
    live_active: bool,
    edits: &LocalEdits,
    prefix: &[OsString],
    out: &mut dyn Write,
    warnings: &mut dyn Write,
) -> bool {
    if !edits.warn_now(quiet) {
        return live_active;
    }
    warn_row(
        inputs,
        quiet,
        counted && !quiet,
        live_active,
        &format!("{} overlay {}", inputs.name, edits.describe(prefix)),
        out,
        warnings,
    )
}

/// In the Git directory of an optional overlay that could not be pulled: the
/// epochs of the first and the last failed run in a row, and the day on which that
/// was said last.
const STUCK_MARKER: &str = "dot-stuck";

/// Count one more failed run of the checkout at `git_dir` and decide whether to
/// say it. Somebody at a prompt hears it every time. Cron mails what is printed,
/// so there it is said once a day, whatever Git's words are, and only when it has
/// lasted for two hours: a closed connection, or another Git that holds a lock,
/// ends by itself. Runs that are further apart are not in a row. A remote that
/// cannot be reached (`unreachable`) is no news at all.
fn tell_stuck(git_dir: Option<&Path>, now: i64, quiet: bool, unreachable: bool) -> bool {
    use crate::update_status::CRON_STALE_AFTER_SECS;

    let path = git_dir.map(|dir| dir.join(STUCK_MARKER));
    let before = path
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| {
            let numbers: Option<Vec<i64>> = text
                .split_whitespace()
                .map(|word| word.parse().ok())
                .collect();
            <[i64; 3]>::try_from(numbers?).ok()
        })
        .filter(|[_, last, _]| (0..=CRON_STALE_AFTER_SECS).contains(&now.saturating_sub(*last)));
    let [first, _, told] = before.unwrap_or([now, now, -1]);
    let day = now / 86_400;
    let lasts = now.saturating_sub(first) >= CRON_STALE_AFTER_SECS;
    let tell = !quiet || !unreachable && lasts && told != day;
    let told = if tell { day } else { told };
    if let Some(path) = path {
        // Best effort: without the record cron says nothing, and the run's own
        // record still has it.
        let _ = std::fs::write(path, format!("{first} {now} {told}\n"));
    }
    tell
}

/// Forget the failed runs of the checkout at `path`, which is up to date. This
/// asks no Git: in a linked work tree the record stays until it is too old to count.
fn unstick(path: &str) {
    let _ = std::fs::remove_file(Path::new(path).join(".git").join(STUCK_MARKER));
}

/// The pull of an optional overlay failed. Without links here the overlay is not
/// in use, and nobody needs to know. With links it is, and then it gets no more
/// updates: say so (see [`tell_stuck`]), and leave the cause for the record.
fn stuck(
    inputs: &PullOverlayInputs<'_>,
    quiet: bool,
    counted: bool,
    mut live_active: bool,
    reason: Reason,
    out: &mut dyn Write,
    warnings: &mut dyn Write,
) -> PullOverlayOutcome {
    let manifests = [inputs.manifest, inputs.legacy_manifest].map(String::from);
    let installed = crate::overlay_sources::Installed::read(inputs.home, &manifests);
    if !installed.has_links(inputs.name) {
        return PullOverlayOutcome {
            status: PullOverlayStatus::Empty,
            rc: 0,
            live_active,
            reason: None,
        };
    }
    let prefix = [OsString::from("-C"), OsString::from(inputs.path)];
    let now = crate::update_engine::now_secs();
    if tell_stuck(
        absolute_git_dir(&prefix).as_deref(),
        now,
        quiet,
        reason.short.is_some(),
    ) {
        live_active = warn_row(
            inputs,
            quiet,
            counted && !quiet,
            live_active,
            &format!("{} overlay is not updated: {}", inputs.name, reason.text),
            out,
            warnings,
        );
    }
    PullOverlayOutcome {
        status: PullOverlayStatus::Stuck,
        rc: 0,
        live_active,
        reason: Some(reason),
    }
}

/// Write an overlay fetch's indented diagnostics, after a header naming
/// the overlay when no visible line above them does (a successful fetch
/// that still printed something, or a failure whose row quiet mode hides).
fn emit_fetch_output(
    inputs: &PullOverlayInputs<'_>,
    output: &[u8],
    header: bool,
    warnings: &mut dyn Write,
) {
    if output.is_empty() {
        return;
    }
    if header {
        inputs
            .log
            .warn(warnings, &format!("  {} fetch output:", inputs.name));
    }
    let _ = warnings.write_all(output);
}

/// The staged clone with both streams discarded, like the shell's
/// `>/dev/null 2>&1` redirect. A failure says what they named. An
/// unreadable umask fails the clone like any other staging failure. That it was
/// stopped is said in any case, also for an optional overlay: it kept the whole
/// update waiting.
fn clone_suppressed(
    inputs: &PullOverlayInputs<'_>,
    effective: &str,
    moves: &mut MoveCache,
    warnings: &mut dyn Write,
) -> Result<(), Reason> {
    let Ok(mask) = read_umask().map(crate::startup::ensure_umask_ceiling) else {
        return Err(Reason::new(NO_CLONE));
    };
    let clone_inputs = CloneOverlayInputs {
        url: effective,
        path: inputs.path,
        candidate: inputs.candidate,
        mask,
        log: inputs.log,
    };
    clone_quietly(inputs.name, &clone_inputs, moves, warnings)
}

/// [`clone_suppressed`] for the overlay `name`.
fn clone_quietly(
    name: &str,
    inputs: &CloneOverlayInputs<'_>,
    moves: &mut MoveCache,
    warnings: &mut dyn Write,
) -> Result<(), Reason> {
    let mut said = Vec::new();
    let end = clone_overlay_staged(inputs, moves, &mut said);
    if end == CloneEnd::Done {
        return Ok(());
    }
    let reason = Reason::from_git(&String::from_utf8_lossy(&said), NO_CLONE);
    if end == CloneEnd::Stopped {
        let warning = format!("  warning: {name} dotfiles {}", reason.text);
        inputs.log.warn(warnings, &warning);
    }
    Err(reason)
}

/// `_pull_overlay`: clone a missing checkout or pull an existing
/// one through the same fetch, fast-path, validation, snapshot,
/// pull, and normalization stages as the base. Stdout carries
/// headers and counted-UI rows; warnings carry the plain warnings.
/// The return code is always 0; only the status varies.
pub fn pull_overlay(
    inputs: &PullOverlayInputs<'_>,
    moves: &mut MoveCache,
    out: &mut dyn Write,
    warnings: &mut dyn Write,
) -> PullOverlayOutcome {
    let name = inputs.name;
    let quiet = is_quiet(inputs.dot_quiet);
    let verbose = crate::progress_ui::arith_value(inputs.dot_verbose.unwrap_or("0")) == Some(1);
    let counted = inputs
        .ui_total
        .and_then(crate::progress_ui::arith_value)
        .is_some_and(|total| total > 0);
    let mut live = inputs.live_active;
    let done = |status: PullOverlayStatus, live_active: bool| PullOverlayOutcome {
        status,
        rc: 0,
        live_active,
        reason: None,
    };
    let failed = |reason: Reason, live_active: bool| PullOverlayOutcome {
        reason: Some(reason),
        ..done(PullOverlayStatus::Failed, live_active)
    };
    let effective = effective_url(inputs.url, inputs.home);
    let prefix = [OsString::from("-C"), OsString::from(inputs.path)];

    // The effective URL rewrites first (an empty URL becomes
    // `$HOME/`), so the shell's emptiness short-circuit never fires
    // and a missing checkout always attempts the staged clone.
    if Path::new(inputs.path).symlink_metadata().is_err() {
        if inputs.optional {
            if clone_suppressed(inputs, &effective, moves, warnings).is_ok() {
                return done(PullOverlayStatus::Cloned, live);
            }
            return done(PullOverlayStatus::Empty, live);
        }
        if counted {
            if verbose {
                live = ui_row(
                    inputs.palette,
                    quiet,
                    live,
                    inputs.multibyte,
                    "running",
                    &format!("{name} dotfiles: cloning"),
                    out,
                );
            }
        } else {
            inputs
                .log
                .log_header(out, &format!("==> Cloning {name} dotfiles..."));
        }
        if let Err(reason) = clone_suppressed(inputs, &effective, moves, warnings) {
            if counted {
                live = ui_row(
                    inputs.palette,
                    quiet,
                    live,
                    inputs.multibyte,
                    "warning",
                    &format!("{name} dotfiles clone failed"),
                    out,
                );
            } else {
                inputs.log.warn(
                    warnings,
                    &format!("  warning: {name} dotfiles clone failed"),
                );
            }
            return failed(reason, live);
        }
        if counted && verbose {
            live = ui_row(
                inputs.palette,
                quiet,
                live,
                inputs.multibyte,
                "changed",
                &format!("{name} dotfiles cloned"),
                out,
            );
        }
        return done(PullOverlayStatus::Cloned, live);
    }

    // Do not replace existing paths during unattended updates. A
    // linked worktree has a `.git` file, and any other path may
    // contain user-owned data.
    if !is_worktree(Path::new(inputs.path)) {
        if counted {
            live = ui_row(
                inputs.palette,
                quiet,
                live,
                inputs.multibyte,
                "warning",
                &format!("{name} overlay path exists but is not a Git worktree"),
                out,
            );
        } else {
            inputs.log.warn(
                warnings,
                &format!(
                    "  warning: {name} overlay path exists but is not a Git worktree; leaving it untouched: {}",
                    inputs.path
                ),
            );
        }
        return failed(Reason::new(NO_WORKTREE), live);
    }

    let (matched, actual) = origin_matches(Path::new(inputs.path), &effective);
    if !matched {
        let (rows, errs, next) = origin_mismatch(
            inputs.palette,
            live,
            inputs.multibyte,
            &OriginMismatch {
                name,
                path: inputs.path,
                expected: &effective,
                actual: &actual,
                ui_total: inputs.ui_total,
                quiet: inputs.dot_quiet,
            },
        );
        let _ = out.write_all(&rows);
        let _ = warnings.write_all(&errs);
        return failed(Reason::new("its origin is not the configured one"), next);
    }

    // A checkout without `@{u}`, or with files half written: dot's own
    // interrupted rebase is
    // healed and pulled; its own rebase that survives `--abort` fails
    // even for optional overlays (mid-rebase files are live and would
    // be linked); the user's session or a detached HEAD warns and
    // skips, optional or not, without failing the update.
    let mut upstream_ok = has_upstream(&prefix) && !ended_while_writing(&prefix);
    if !upstream_ok {
        if let Some(stranded) = stranded_head(&prefix) {
            let lost = stranded.kind == StrandedHead::LostUpstream;
            let own = stranded.fails();
            let tell = if own && quiet {
                // It stops the whole update until somebody acts, so cron says
                // it once a day.
                let day = crate::update_engine::now_secs() / 86_400;
                let dir = absolute_git_dir(&prefix);
                throttled(dir.as_deref(), &format!("Unaborted {day}\n"), quiet)
            } else {
                stranded.warn_now(quiet)
            };
            if tell {
                live = warn_row(
                    inputs,
                    quiet,
                    // Cron hides every row, and nothing else tells that this
                    // checkout no longer follows anything.
                    counted && !(quiet && (lost || own)),
                    live,
                    &format!("{name} overlay {}", stranded.describe(&prefix)),
                    out,
                    warnings,
                );
            }
            if stranded.fails() {
                return failed(Reason::new(UNABORTED), live);
            }
            if lost {
                return done(PullOverlayStatus::LostUpstream, live);
            }
            upstream_ok = stranded.kind == StrandedHead::Healed && has_upstream(&prefix);
            if !upstream_ok {
                return done(PullOverlayStatus::Skipped, live);
            }
        }
    }
    if !upstream_ok {
        if counted && verbose {
            live = ui_row(
                inputs.palette,
                quiet,
                live,
                inputs.multibyte,
                "skipped",
                &format!("{name} dotfiles pull skipped (no upstream)"),
                out,
            );
        }
        return done(PullOverlayStatus::Skipped, live);
    }
    // Before any fetch or rebase: conflict markers in live files must
    // never read as `current`, and nothing may rebase over them. This
    // fails optional overlays too: it is local state, not access.
    match check_index(&prefix) {
        IndexCheck::Clean => {}
        IndexCheck::Session(session) => {
            if session.warn_now(quiet) {
                live = warn_row(
                    inputs,
                    quiet,
                    counted,
                    live,
                    &format!("{name} overlay {}", session.describe(&prefix)),
                    out,
                    warnings,
                );
            }
            return done(PullOverlayStatus::Skipped, live);
        }
        IndexCheck::Unmerged(unmerged) => {
            if unmerged.warn_now(quiet) {
                live = warn_row(
                    inputs,
                    quiet,
                    counted,
                    live,
                    &format!("{name} overlay {}", unmerged.describe(&prefix)),
                    out,
                    warnings,
                );
            }
            return failed(Reason::new(unmerged.reason()), live);
        }
    }
    // The fetch's own diagnostics are held until the outcome is known, so
    // they print under the line that names this overlay instead of ahead
    // of it (or, with that line hidden, under a header that names it).
    let mut fetch_output = Vec::new();
    let mut unsaid = Vec::new();
    let fetched = prepare_overlay_upstream(
        Path::new(inputs.path),
        inputs.optional.then_some(&mut unsaid),
        inputs.prefetch,
        &mut fetch_output,
    );
    let fetch_reason = |problem: u8, said: &[u8]| match problem {
        1 => Reason::new(NO_UPSTREAM),
        _ => Reason::from_git(&String::from_utf8_lossy(said), NO_FETCH),
    };
    let upstream = match fetched {
        Ok(upstream) => {
            emit_fetch_output(inputs, &fetch_output, true, warnings);
            upstream
        }
        Err(problem) => {
            if inputs.optional {
                emit_fetch_output(inputs, &fetch_output, true, warnings);
                unsaid.extend_from_slice(&fetch_output);
                let reason = fetch_reason(problem, &unsaid);
                return stuck(inputs, quiet, counted, live, reason, out, warnings);
            }
            if counted {
                live = ui_row(
                    inputs.palette,
                    quiet,
                    live,
                    inputs.multibyte,
                    "warning",
                    &format!("{name} dotfiles pull failed"),
                    out,
                );
            } else {
                inputs
                    .log
                    .warn(warnings, &format!("  warning: {name} dotfiles pull failed"));
            }
            emit_fetch_output(inputs, &fetch_output, counted && quiet, warnings);
            return failed(fetch_reason(problem, &fetch_output), live);
        }
    };
    settle_interrupted(&prefix, &upstream);
    // Match the base fast path, including local-delta policy and a
    // final HEAD generation check before accepting the checkout.
    let (accept_status, head_before) = accept_current_generation(
        &prefix,
        "overlay",
        &upstream,
        inputs.candidate,
        inputs.log,
        warnings,
    );
    match accept_status {
        0 => {
            unstick(inputs.path);
            return done(PullOverlayStatus::Current, live);
        }
        1 => {}
        _ => {
            inputs.log.warn(
                warnings,
                &format!(
                    "  warning: {name} overlay local generation failed validation or changed during synchronization"
                ),
            );
            return failed(Reason::new(LOCAL_GENERATION), live);
        }
    }
    if !validate_candidate_tree(
        &prefix,
        "overlay",
        &upstream,
        inputs.candidate,
        inputs.log,
        warnings,
    ) {
        if inputs.optional {
            let reason = Reason::new(CANDIDATE);
            return stuck(inputs, quiet, counted, live, reason, out, warnings);
        }
        inputs.log.warn(
            warnings,
            &format!("  warning: {name} overlay candidate failed reserved-path validation"),
        );
        return failed(Reason::new(CANDIDATE), live);
    }
    // In-memory `identity\trelative` text, not a temp file: nothing to
    // release, and it must never reach a path API (see `pull_base`).
    let snapshot =
        match snapshot_updated_path_parents(&prefix, inputs.path, &head_before, &upstream) {
            Some(snapshot) => snapshot,
            None => return failed(Reason::new(FOLDERS), live),
        };
    if !repo_head_is(&prefix, &head_before) {
        inputs.log.warn(
            warnings,
            &format!("  warning: {name} overlay changed during synchronization"),
        );
        return failed(Reason::new(MOVED), live);
    }

    // The prefix carries `-C <path>`; the pull command supplies the
    // `git` binary itself.
    let edits = LocalEdits::find(&prefix, &upstream, inputs.extra_args);
    let command = edits.pull_command(&prefix, &upstream, inputs.extra_args);

    if inputs.optional {
        // The optional pull runs under `DOT_QUIET=1`, restored by
        // dropping the flag instead of mutating shared state.
        let repo_inputs = PullRepoInputs {
            home: inputs.home,
            root: inputs.path,
            base: inputs.base,
            quarantine: inputs.quarantine.clone(),
            overlays: inputs.overlays,
            dest: inputs.dest,
            manifest: inputs.manifest,
            legacy_manifest: inputs.legacy_manifest,
            euid: inputs.euid,
            source_root: inputs.source_root,
            tmp: inputs.tmp,
            tool: inputs.tool,
            command: &command,
            quiet: true,
            verbose,
            log: inputs.log,
        };
        let rebase = RebaseGuard::arm(&prefix, &head_before, &upstream);
        if let Some(session) = rebase.user_session(&prefix) {
            if session.warn_now(quiet) {
                live = warn_row(
                    inputs,
                    quiet,
                    counted,
                    live,
                    &format!("{name} overlay {}", session.describe(&prefix)),
                    out,
                    warnings,
                );
            }
            return done(PullOverlayStatus::Skipped, live);
        }
        // Never replayed over the same failure every run.
        if rebase.repeats_failure() {
            let reason = Reason::new(REPEATED);
            return stuck(inputs, quiet, counted, live, reason, out, warnings);
        }
        if edits.block() {
            return done(
                PullOverlayStatus::LocalEdits,
                warn_edits(inputs, quiet, counted, live, &edits, &prefix, out, warnings),
            );
        }
        edits.prepare(&prefix, &upstream);
        rebase.begin();
        if let Err(reason) = pull_repo(&repo_inputs, moves, out, warnings) {
            // A rebase of its own left in progress is not an access
            // problem: surface it (with the command for this checkout)
            // instead of hiding it behind the quiet empty status.
            if !rebase.abort_failed(&prefix) {
                live = warn_row(
                    inputs,
                    quiet,
                    counted,
                    live,
                    &format!("{name} overlay {}", unaborted(&prefix)),
                    out,
                    warnings,
                );
                return failed(Reason::new(UNABORTED), live);
            }
            return stuck(inputs, quiet, counted, live, reason, out, warnings);
        }
        rebase.succeeded();
        unstick(inputs.path);
        edits.settle(&prefix);
        let head_after = repo_head(&prefix);
        let mut status = PullOverlayStatus::Current;
        if !head_before.is_empty() && !head_after.is_empty() && head_before != head_after {
            let normalized = read_umask()
                .map(crate::startup::ensure_umask_ceiling)
                .is_ok_and(|mask| {
                    normalize_updated_paths(
                        &prefix,
                        inputs.path,
                        "overlay",
                        &head_before,
                        &head_after,
                        &snapshot,
                        inputs.home,
                        inputs.overlays,
                        mask,
                    )
                });
            if !normalized {
                return failed(Reason::new(NOT_NORMALIZED), live);
            }
            status = PullOverlayStatus::Changed;
        }
        return done(status, live);
    }

    if counted {
        if verbose {
            live = ui_row(
                inputs.palette,
                quiet,
                live,
                inputs.multibyte,
                "running",
                &format!("{name} dotfiles: pulling"),
                out,
            );
        }
    } else {
        inputs
            .log
            .log_header(out, &format!("==> Pulling {name} dotfiles..."));
    }
    let repo_inputs = PullRepoInputs {
        home: inputs.home,
        root: inputs.path,
        base: inputs.base,
        quarantine: inputs.quarantine.clone(),
        overlays: inputs.overlays,
        dest: inputs.dest,
        manifest: inputs.manifest,
        legacy_manifest: inputs.legacy_manifest,
        euid: inputs.euid,
        source_root: inputs.source_root,
        tmp: inputs.tmp,
        tool: inputs.tool,
        command: &command,
        quiet,
        verbose,
        log: inputs.log,
    };
    let rebase = RebaseGuard::arm(&prefix, &head_before, &upstream);
    if let Some(session) = rebase.user_session(&prefix) {
        if session.warn_now(quiet) {
            live = warn_row(
                inputs,
                quiet,
                counted,
                live,
                &format!("{name} overlay {}", session.describe(&prefix)),
                out,
                warnings,
            );
        }
        return done(PullOverlayStatus::Skipped, live);
    }
    if rebase.repeats_failure() {
        live = warn_row(
            inputs,
            quiet,
            counted,
            live,
            &format!("{name} overlay {}", repeated_failure(&prefix)),
            out,
            warnings,
        );
        return failed(Reason::new(REPEATED), live);
    }
    if edits.block() {
        return done(
            PullOverlayStatus::LocalEdits,
            warn_edits(inputs, quiet, counted, live, &edits, &prefix, out, warnings),
        );
    }
    edits.prepare(&prefix, &upstream);
    rebase.begin();
    if let Err(reason) = pull_repo(&repo_inputs, moves, out, warnings) {
        if !rebase.abort_failed(&prefix) {
            inputs.log.warn(
                warnings,
                &format!("  warning: {name} overlay {}", unaborted(&prefix)),
            );
        }
        live = warn_row(
            inputs,
            quiet,
            counted,
            live,
            &format!("{name} dotfiles pull failed"),
            out,
            warnings,
        );
        return failed(reason, live);
    }
    rebase.succeeded();
    edits.settle(&prefix);
    let head_after = repo_head(&prefix);
    let mut status = PullOverlayStatus::Current;
    if !head_before.is_empty() && !head_after.is_empty() && head_before != head_after {
        let normalized = read_umask()
            .map(crate::startup::ensure_umask_ceiling)
            .is_ok_and(|mask| {
                normalize_updated_paths(
                    &prefix,
                    inputs.path,
                    "overlay",
                    &head_before,
                    &head_after,
                    &snapshot,
                    inputs.home,
                    inputs.overlays,
                    mask,
                )
            });
        if !normalized {
            inputs.log.warn(
                warnings,
                &format!("  warning: {name} overlay mode normalization failed"),
            );
            return failed(Reason::new(NOT_NORMALIZED), live);
        }
        if counted && verbose {
            live = ui_row(
                inputs.palette,
                quiet,
                live,
                inputs.multibyte,
                "changed",
                &format!("{name} dotfiles updated"),
                out,
            );
        }
        status = PullOverlayStatus::Changed;
    } else if counted && verbose {
        live = ui_row(
            inputs.palette,
            quiet,
            live,
            inputs.multibyte,
            "ok",
            &format!("{name} dotfiles current"),
            out,
        );
    }
    done(status, live)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repos_pull_support::tests::{StalledRemote, with_short_patience};

    #[test]
    fn cron_names_a_stuck_overlay_once_a_day_when_it_lasts() {
        let scope = dot_test_support::TempDir::new("overlay-stuck").expect("fixture");
        let start = 1_800_000_000 / 86_400 * 86_400;
        let tell = |minutes: i64, quiet: bool, unreachable: bool| {
            tell_stuck(Some(scope.path()), start + minutes * 60, quiet, unreachable)
        };
        let cron = |minutes: i64| tell(minutes, true, false);
        // Not before two hours, then once a day.
        let said: Vec<i64> = (0..48 * 2 + 1)
            .map(|run| run * 30)
            .filter(|minutes| cron(*minutes))
            .collect();
        assert_eq!(said, [120, 24 * 60, 48 * 60]);
        // At a prompt always, and cron has nothing to add on that day.
        let day = 3 * 24 * 60;
        assert!(!cron(day), "after a pause it counts from the start");
        assert!(tell(day + 10, false, false) && tell(day + 20, false, false));
        assert!((1..10).all(|run| !cron(day + 20 + run * 30)));
        // No words about a remote that cannot be reached, for however long.
        let day = 5 * 24 * 60;
        assert!((0..96).all(|run| !tell(day + run * 30, true, true)));
        assert!(tell(day + 96 * 30, false, true), "at a prompt it is said");
        // Damaged, or from a clock that was ahead: it starts again.
        for text in ["", "x y z\n", "1 2\n", "9999999999 9999999999 0\n"] {
            std::fs::write(scope.path().join(STUCK_MARKER), text).expect("marker");
            assert!(!cron(8 * 24 * 60), "{text:?}");
        }
        // A folder that takes no record: cron stays quiet, the prompt does not.
        assert!(!tell_stuck(
            Some(Path::new("/nonexistent")),
            start,
            true,
            false
        ));
        assert!(tell_stuck(None, start, false, false));
    }

    #[test]
    fn a_first_clone_that_stands_still_is_named_also_for_an_optional_overlay() {
        let stalled = StalledRemote::new("optional-clone");
        let home = stalled.work.join("home");
        std::fs::create_dir(&home).expect("home");
        let program = stalled.git_with_its_transport();
        let mut warnings = Vec::new();
        let end = crate::init_client_identity::with_host_git(&program, || {
            let url = "ssh://example.invalid/repo";
            crate::repos_pull_clone::tests::with_inputs(&home, url, |inputs| {
                with_short_patience(|| {
                    clone_quietly("extra", inputs, &mut MoveCache::default(), &mut warnings)
                })
            })
        });
        assert!(end.is_err());
        assert_eq!(
            String::from_utf8(warnings).expect("UTF-8"),
            "  warning: extra dotfiles clone stopped: nothing arrived for 2 seconds\n"
        );
    }
}
