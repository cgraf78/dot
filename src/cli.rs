//! Command dispatch for the native `dot` CLI.
//!
//! Hand-rolled parsing over `std::env::args_os`, no CLI framework: the
//! command set, and startup latency is a first-class budget (see
//! `tests/perf_budget.rs`). Streams are injected so tests capture output
//! without subprocesses. [`dispatch`] is the single routing table and its
//! exhaustive match keeps every public command wired.
//!
//! [`Command::Update`] uses the sequencer's flag parser
//! ([`crate::update::parse_update_flags`]) and runs end to end through
//! [`update_run::run`](crate::update_run::run), with a native lock and
//! native engine. `init` runs through [`init_client_command::run`];
//! `fetch`/`push`/`status`/`diff` through overlay resolution
//! ([`crate::overlays::resolve`]) plus the matching
//! [`crate::repos_commands`] kernel. Native [`Command::Test`] owns discovery,
//! scheduling, result collection, timeout and cancellation directly.
//! The startup prelude ([`crate::startup`]) runs at the top of [`run`]: the re-exec
//! guard (exit 1) then `dot_config_load || exit 2` before dispatch
//! for every command.

use std::ffi::{OsStr, OsString};
use std::io::IsTerminal as _;
use std::io::Write;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};

use crate::errors::Error;
use crate::init_client_command;
use crate::init_client_engine;
use crate::init_client_identity as identity;
use crate::init_client_record::TransactionRecord;
use crate::version;

/// Native argv bytes for command matching.
///
/// On Unix this is the exact argv encoding: command names are pure
/// ASCII, so non-UTF8 input falls through to "unknown command" and the
/// diagnostic echoes the original bytes (not U+FFFD replacements,
/// which would break stderr byte parity with the shell). Elsewhere the
/// platform has no byte argv to be faithful to, so lossy text is the
/// only available behavior.
#[cfg(unix)]
fn argv_bytes(arg: &OsString) -> Vec<u8> {
    // `OsStr::as_encoded_bytes` is inherent (no trait import needed):
    // the exact argv bytes, no UTF-8 validation involved.
    arg.as_os_str().as_encoded_bytes().to_vec()
}

/// Fallback where argv has no byte form to preserve (see above).
#[cfg(not(unix))]
fn argv_bytes(arg: &OsString) -> Vec<u8> {
    arg.to_string_lossy().into_owned().into_bytes()
}

/// Exact help bytes, including the trailing newline. One literal per line:
/// a `\`-continued literal would strip the two-space command indent.
/// Pinned directly by `tests/cli.rs`.
pub const HELP: &str = concat!(
    "usage: dot <command> [<args>]\n",
    "\n",
    "Commands:\n",
    "  update           Converge the base repository, overlays, hooks, and provider\n",
    "  pull             Alias for update\n",
    "  fetch            Fetch the base repository and active Git overlays\n",
    "  push             Push the base repository and active Git overlays\n",
    "  status           Show base and overlay status\n",
    "  diff             Show base and overlay differences\n",
    "  cron             Show the installed user crontab\n",
    "  doctor           Run core and configured extension health checks\n",
    "  test             Run configured tests; provider suite is opt-in\n",
    "  init             Initialize or resume a client dotfiles repository\n",
    "  help             Show this command summary\n",
    "\n",
    "Run `dot init --help` for initialization and recovery syntax.\n",
);

/// Public process exit-code contract:
/// `0` success, `1` error/unknown command, `2` usage/config failure,
/// `75` lock busy, `125` for an unverifiable owned-subprocess cleanup,
/// and `128 + signal` for handled HUP, INT, QUIT, or TERM. Passthrough
/// foreground children (git fetch/push, interactive sudo) report the
/// reaped leader status instead of `125` on normal completion, like
/// the shell; the strict `125` applies to owned sessions and the
/// dependency-provider path. Numeric codes cross the process boundary
/// into scripts and CI gates, so non-signal codes are named constants
/// rather than duplicated inline.
pub const EXIT_SUCCESS: i32 = 0;
/// Generic failure (unknown command today; repo-failure paths reuse it
/// per the historical shell `return 1` sites).
pub const EXIT_ERROR: i32 = 1;
/// Config/usage failure (`dot_config_load || exit 2` in
/// `lib/dot/main.sh`, owned by the [`crate::startup`] prelude).
/// Named so the startup gate shares one value with later usage errors.
pub const EXIT_USAGE: i32 = 2;

/// Command dispatch decision.
///
/// One variant per shell `case` arm. Each variant names the kernel that
/// executes it plus the shell's exit-code contract. The headline
/// contract: the dispatcher returns `0` unless an arm says otherwise —
/// `update`/`fetch`/`push`/`status`/`diff`/`doctor`/`init`/`cron` ignore
/// their kernels' statuses and succeed whenever setup does; only the
/// early `return` sites (lock/resolve failures) and `test` (which
/// records its runner status) propagate nonzero codes. Pinned directly in
/// `tests/cli.rs` with stubbed kernels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// `update`, plus `pull` (the shell recurses into the `update`
    /// arm): native update-lock acquisition (failure returns its status,
    /// e.g. lock-busy `75`), then the native update engine, wired to
    /// [`update_run::run`](crate::update_run::run).
    ///
    /// Exit-code note: the dispatcher text ignores the kernel status
    /// (`0` regardless), but production runs under `set -euo pipefail`
    /// (`bin/dot`, `lib/dot/main.sh`), so a failing kernel exits the
    /// process with its own code before the dispatcher resumes —
    /// `dot update` reports a failure as `1`, pinned against
    /// `bin/dot`; see the [`Command::Init`] contract. Lock
    /// acquisition is native here and for `init`.
    Update,
    /// `fetch`: `_dot_resolve_overlays fetch` (failure returns `1`),
    /// then `_repo_fetch_all "$@"`. Wired through `run_repos` using
    /// [`crate::overlays::resolve`] plus
    /// [`crate::repos_commands::fetch_all`].
    ///
    /// Exit-code note: the dispatcher text ignores the kernel status
    /// (`0` regardless), but production runs under `set -euo
    /// pipefail` (`bin/dot`, `lib/dot/main.sh`), so a failing kernel
    /// exits the process with its own code before the dispatcher
    /// resumes — a rejected base push exits `1`, pinned against
    /// `bin/dot`. `run_repos` therefore reports the kernel's code
    /// directly (the [`Command::Init`] precedent).
    Fetch,
    /// `push`: `_dot_resolve_overlays inspect` (failure returns `1`),
    /// then `_repo_push_all "$@"`. Wired through `run_repos` using
    /// [`crate::overlays::resolve`] plus
    /// [`crate::repos_commands::push_all`]. Kernel codes cross the
    /// process boundary under `set -euo pipefail` (see
    /// [`Command::Fetch`]).
    Push,
    /// `status`: `_dot_resolve_overlays inspect` (failure returns
    /// `1`), then `_repo_status_all "$@"`. Wired through `run_repos` using
    /// [`crate::overlays::resolve`] plus
    /// [`crate::repos_commands::status_all`]. Kernel codes cross the
    /// process boundary under `set -euo pipefail` (see
    /// [`Command::Fetch`]).
    Status,
    /// `diff`: `_dot_resolve_overlays inspect` (failure returns `1`),
    /// then `_repo_diff_all "$@"`. Wired through `run_repos` using
    /// [`crate::overlays::resolve`] plus
    /// [`crate::repos_commands::diff_all`]. Kernel codes cross the
    /// process boundary under `set -euo pipefail` (see
    /// [`Command::Fetch`]).
    Diff,
    /// `cron`: `crontab -l`, falling back to `no crontab installed`
    /// (always `0`). Executed in [`run`] — no kernel, owned here.
    Cron,
    /// `doctor`: owner traps, `DOT_OVERLAY_DISCOVERY_SILENT=1`,
    /// `_dot_resolve_overlays inspect` (`|| true` — failure ignored),
    /// then `_dot_doctor` (the dispatcher text ignores the status
    /// with `return "$rc"`, but production runs under `set -euo
    /// pipefail`, so a failing kernel exits the process with its own
    /// code before the dispatcher resumes — the [`Command::Init`]
    /// precedent, pinned against `bin/dot`). The native coordinator owns the
    /// complete check, extension, and rendering path.
    Doctor,
    /// Native suite supervisor: inspect resolution gates discovery; argument
    /// validation, trusted launch, bounded scheduling and owned cancellation
    /// report their aggregate status directly.
    Test,
    /// `init`: owner traps, then [`init_needs_lock`] decides the
    /// nested `case ${1:-}` — `_dot_update_lock_acquire` unless the
    /// first argument is `--status`, `--help`, or `-h` (lock failure
    /// returns its status), and also whenever the parsed mode rolls back
    /// or runs — then `dot_init_command "$@"`, wired to
    /// [`init_client_command::run`] (see `run_init` below).
    ///
    /// Exit-code note: the dispatcher text ignores the kernel status
    /// (`0` regardless), but production runs under `set -euo pipefail`
    /// (`bin/dot`, `lib/dot/main.sh`), so a failing kernel exits the
    /// process with its own code before the dispatcher resumes —
    /// `dot init --bogus` exits `1`, pinned against `bin/dot`.
    /// [`run`] therefore reports the kernel's code directly. Native
    /// initialization holds one operation lock through convergence.
    Init,
    /// Anything else: `dot: unknown command: %s` on stderr, `1`.
    Unknown,
}

impl Command {
    /// The word of a command that takes the operation lock, for its notices
    /// and its limits (see [`crate::operation_turn`]).
    fn operation_word(self) -> &'static str {
        match self {
            Self::Update => "update",
            Self::Init => "init",
            Self::Push => "push",
            Self::Fetch => "fetch",
            Self::Doctor => "doctor",
            Self::Test => "test",
            Self::Status | Self::Diff | Self::Cron | Self::Unknown => "",
        }
    }
}

/// Whether the arguments of `dot test` only ask which suites there are.
fn lists_suites(args: &[OsString]) -> bool {
    args.iter().any(|arg| arg == "--list" || arg == "-l")
}

/// Decide the [`Command`] for raw command bytes, exactly like the
/// shell `case $command in`.
///
/// Byte matching (never decoded): command names are pure ASCII, and
/// the shell match is case-sensitive (`shopt -u nocasematch` in
/// `bin/dot`), so any non-listed bytes — including `help`, `version`,
/// flags, and the empty string — decide [`Command::Unknown`]. Those
/// never reach here from [`run`], which pre-handles them exactly like
/// `main.sh` does before calling `dot_command_dispatch`; the `Unknown`
/// decision documents what the shell function itself would do with
/// them (notably `dot: unknown command: help` for no argument).
pub fn dispatch(command: &[u8]) -> Command {
    match command {
        b"update" | b"pull" => Command::Update,
        b"fetch" => Command::Fetch,
        b"push" => Command::Push,
        b"status" => Command::Status,
        b"diff" => Command::Diff,
        b"cron" => Command::Cron,
        b"doctor" => Command::Doctor,
        b"test" => Command::Test,
        b"init" => Command::Init,
        _ => Command::Unknown,
    }
}

/// The `init` arm's nested `case ${1:-}`: whether `init` acquires the
/// update lock before running `dot_init_command`.
///
/// `first_arg` is the first argument after the command (post-`shift`
/// `$1`); `None` is no argument at all, which the shell's `${1:-}`
/// spells as empty and routes to `*` (acquire). Only the read-only
/// probes `--status`, `--help`, and `-h` skip the lock. The owning
/// `init` uses this to decide whether the operation lock is required.
pub fn init_acquires_lock(first_arg: Option<&[u8]>) -> bool {
    match first_arg {
        Some(arg) => {
            arg != b"--status".as_slice() && arg != b"--help".as_slice() && arg != b"-h".as_slice()
        }
        None => true,
    }
}

/// Whether `dot init ARGS` takes the update lock: the shell's
/// first-argument rule ([`init_acquires_lock`]), plus a rollback the
/// command will actually run. The parser lets the last mode flag win, so
/// `dot init --status --rollback` rolls back; the first-argument rule alone
/// (the shell's too) ran that rollback without the lock that `dot update`
/// and every other mutating `dot init` hold. Only a leading `--status` can
/// reach the second clause, and only `--rollback` can change its mode; a
/// rollback with an origin or a branch is refused without mutating
/// anything, so it keeps its old status under contention.
pub fn init_needs_lock(args: &[Vec<u8>]) -> bool {
    init_acquires_lock(args.first().map(Vec::as_slice))
        || matches!(
            init_client_command::parse(args),
            init_client_command::ParseOutcome::Args(parsed)
                if parsed.mode == init_client_command::InitMode::Rollback
                    && parsed.origin.is_empty()
                    && parsed.branch.is_empty()
        )
}

/// Run the CLI writing to the given streams; returns the exit code.
///
/// Streams are parameters — not captured globals — so parity tests feed
/// `Vec<u8>` buffers and assert exact bytes without spawning subprocesses
/// (subprocess-per-assertion would make the suite slow and flaky under
/// load, and would hide the byte contract behind shell quoting).
/// The first argument is the command (`${1:-help}` in shell terms);
/// remaining arguments are accepted and ignored by `help`/`version`,
/// matching the shell dispatcher, which shifts once and never inspects
/// `$@` for these commands. Each command owns its own
/// parser; nothing here may grow flags implicitly.
pub fn run(
    args: impl IntoIterator<Item = OsString>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let env = std::env::vars_os().collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let runtime = crate::app::Runtime::from_env(&env, &cwd)
        .expect("the current directory fallback is absolute");
    let args = args.into_iter().collect::<Vec<_>>();
    crate::app::run_direct(
        &runtime,
        &args,
        &mut crate::app::Streams::new(stdout, stderr),
    )
}

/// Run the CLI with a preconstructed immutable runtime.
pub(crate) fn run_with_runtime(
    runtime: &crate::app::Runtime,
    args: &[OsString],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let mut args = args.iter().cloned();
    let command = args.next().unwrap_or_default();
    let command = argv_bytes(&command);
    let command = command.as_slice();
    // One owner covers every subprocess-capable phase, including the revision
    // probe shared by help/version. Otherwise an informational command can be
    // terminated while its isolated Git child survives without an owner.
    let signals = match crate::cleanup::Signals::for_runtime(runtime) {
        Ok(signals) => signals,
        Err(_) => return EXIT_ERROR,
    };
    // Shell matches `${1:-help}`: empty or missing command shows help.
    // The empty-string arm matters because `run([])` (no argv at all,
    // as in tests) must behave like bare `dot`, not like an error.
    // The re-exec guard precedes every command. Informational commands then
    // return without reading user configuration, matching the shell entry
    // point; operational commands load configuration before dispatch.
    // Every Git child, including the revision probe shared by help/version,
    // runs the host Git outside the client-controlled roots when one exists.
    // Worker threads that spawn Git rebind it explicitly (the binding is
    // thread-local so in-process runtimes cannot observe each other).
    let host_git = if dispatch(command) == Command::Init {
        runtime.init_host_git()
    } else {
        runtime.host_git().map(Path::to_path_buf)
    };
    let _host_git = host_git
        .as_deref()
        .map(crate::init_client_identity::bind_host_git_for_scope);
    if crate::startup::informational_command(command) {
        let code = {
            let mut stdout = signals.writer(stdout);
            let mut stderr = signals.writer(stderr);
            if let Err(failure) = crate::startup::check_reexec(runtime) {
                let _ = stderr.write_all(failure.line().as_bytes());
                let _ = stderr.write_all(b"\n");
                failure.code()
            } else {
                match command {
                    b"" | b"help" | b"-h" | b"--help" => {
                        if stdout.write_all(HELP.as_bytes()).is_err() {
                            EXIT_ERROR
                        } else {
                            EXIT_SUCCESS
                        }
                    }
                    _ => {
                        if writeln!(stdout, "{}", version::version_line()).is_err() {
                            EXIT_ERROR
                        } else {
                            EXIT_SUCCESS
                        }
                    }
                }
            }
        };
        return signals.finish(code);
    }
    // Operational commands share one process-wide signal owner from before
    // configuration and repository identity inspection until their final
    // status is selected. Nested guards would either deadlock on the owner
    // mutex or reset the first-signal latch between adjacent subprocesses.
    let rest: Vec<OsString> = args.collect();
    let code = {
        let mut stdout = signals.writer(stdout);
        let mut stderr = signals.writer(stderr);
        (|| -> i32 {
            let selected = dispatch(command);
            let home = runtime.home().to_string_lossy();
            let state = runtime.state_home().to_string_lossy();
            // Init's host-Git capability (bound above) must cover startup
            // revision checks, client-identity selection, and the engine
            // itself. A resumable transaction can already have moved a
            // client-owned wrapper's helper, so init refuses the PATH
            // fallback that other commands keep. The process-wide signal
            // owner is already active here, before any Git child is launched.
            if selected == Command::Init && host_git.is_none() {
                let _ = writeln!(
                    stderr,
                    "dot init: {}",
                    crate::init_client_identity::NO_HOST_GIT
                );
                return EXIT_ERROR;
            }
            // Doctor's arguments are settled before configuration loads, so
            // `dot doctor --help` works even when the config is what is broken.
            if selected == Command::Doctor {
                let raw: Vec<Vec<u8>> = rest.iter().map(argv_bytes).collect();
                let refs: Vec<&[u8]> = raw.iter().map(Vec::as_slice).collect();
                let request = crate::doctor::parse_args(&refs);
                // The re-exec guard still precedes everything doctor prints.
                if request != crate::doctor::Request::Run {
                    if let Err(failure) = crate::startup::check_reexec(runtime) {
                        let _ = stderr.write_all(failure.line().as_bytes());
                        let _ = stderr.write_all(b"\n");
                        return failure.code();
                    }
                }
                match request {
                    crate::doctor::Request::Run => {}
                    crate::doctor::Request::Help => {
                        return if stdout.write_all(crate::doctor::USAGE.as_bytes()).is_err() {
                            EXIT_ERROR
                        } else {
                            EXIT_SUCCESS
                        };
                    }
                    crate::doctor::Request::Unexpected(arg) => {
                        let _ = stderr.write_all(b"dot doctor: unexpected argument: ");
                        let _ = stderr.write_all(&arg);
                        let _ = stderr.write_all(b"\nRun `dot doctor --help` for usage.\n");
                        return EXIT_USAGE;
                    }
                }
            }
            // One operation lock per account, taken before configuration
            // or repository state is read: mutations (`update`, `init`,
            // `push`) hold it exclusively, inspections (`test`, `doctor`,
            // `fetch`) shared, so an inspection never reads a tree a
            // mutation is pulling or relinking and a mutation never
            // starts under an inspection. Who queues for its turn, and
            // for how long, is `operation_turn`'s decision; a refusal is
            // exit 75, silent for `update --cron` exactly like the update
            // lock it precedes. Help and read-only probes take no lock.
            let help_arg = rest.iter().any(|arg| arg == "-h" || arg == "--help");
            let raw_args: Vec<Vec<u8>> = rest.iter().map(argv_bytes).collect();
            let operation = if selected == Command::Update {
                let refs: Vec<&[u8]> = raw_args.iter().map(Vec::as_slice).collect();
                (!crate::update::help_requested(&refs))
                    .then_some(crate::update_lock::OperationMode::Exclusive)
            } else if selected == Command::Init {
                init_needs_lock(&raw_args).then_some(crate::update_lock::OperationMode::Exclusive)
            } else if selected == Command::Push && !help_arg {
                Some(crate::update_lock::OperationMode::Exclusive)
            } else if matches!(selected, Command::Fetch | Command::Doctor | Command::Test)
                && !help_arg
            {
                Some(crate::update_lock::OperationMode::Shared)
            } else {
                None
            };
            // An update with no absolute HOME cannot take the HOME-keyed
            // lock. When configuration still resolves through an
            // absolute XDG root, that refusal has always been a silent
            // exit 1 from the state resolver; when it does not, the
            // startup config diagnostic owns the error, so fall through
            // to it without a lock.
            let operation = if selected == Command::Update
                && operation.is_some()
                && !runtime.home().is_absolute()
            {
                if runtime.config_home().is_absolute() {
                    return EXIT_ERROR;
                }
                None
            } else {
                operation
            };
            // Nobody waits for an update that hangs, least of all the command
            // that has to report it. Doctor only reads, so it runs beside one.
            let operation = operation.filter(|_| {
                selected != Command::Doctor
                    || crate::update_lock::hung_mutation(
                        runtime.home(),
                        crate::update_engine::now_secs(),
                    )
                    .is_none()
            });
            let mut waited = std::time::Duration::ZERO;
            let _operation_guard = match operation {
                Some(mode) => {
                    let quiet =
                        selected == Command::Update && rest.iter().any(|arg| arg == "--cron");
                    let prior = runtime
                        .value("DOT_UPDATE_LOCK_TOKEN")
                        .and_then(OsStr::to_str)
                        .filter(|value| !value.is_empty());
                    let log = crate::log::Log::new(false, false);
                    let word = selected.operation_word();
                    let installed = crate::handoff::InstalledProgram::of(runtime.source_root());
                    let answer = crate::operation_turn::acquire(
                        &crate::operation_turn::Request {
                            home: runtime.home(),
                            legacy_state: runtime.state_home(),
                            command: word,
                            mode,
                            prior_token: prior,
                            // Shells ask for the list of suites while the
                            // user presses Tab: an answer now, or none.
                            limit: crate::operation_turn::limit(word, runtime)
                                .filter(|_| !(word == "test" && lists_suites(&rest))),
                            quiet,
                        },
                        &log,
                        &mut stderr,
                    );
                    waited = answer.waited;
                    match answer.result {
                        Ok(guard) => {
                            // Meanwhile an update may have installed another
                            // Dot. Start that one: it reads its own library
                            // files, and asks for the lock again.
                            let replacement = installed.replacement().filter(|_| !waited.is_zero());
                            if let Some(program) = replacement {
                                let word = OsString::from_vec(command.to_vec());
                                let mut env = runtime.env().clone();
                                let total =
                                    crate::update_engine::waited_seconds(&env) + waited.as_secs();
                                env.insert(
                                    OsString::from(crate::update_engine::WAITED_ENV),
                                    OsString::from(total.to_string()),
                                );
                                let handoff = crate::handoff::Handoff::new(
                                    program,
                                    std::iter::once(word).chain(rest.iter().cloned()).collect(),
                                    env,
                                    (selected == Command::Update).then(|| {
                                        let trigger = if quiet {
                                            crate::update_status::Trigger::Cron
                                        } else {
                                            crate::update_status::Trigger::Manual
                                        };
                                        (runtime.state_home().to_path_buf(), trigger)
                                    }),
                                );
                                if runtime.request_exec(handoff) {
                                    return EXIT_SUCCESS;
                                }
                            }
                            Some(guard)
                        }
                        Err(error @ crate::errors::Error::LockBusy { .. }) => {
                            // An update refused here never reaches
                            // `update_run`, which records the run when the
                            // mkdir lock refuses it; record it here so the
                            // run keeps its outcome.
                            if selected == Command::Update {
                                crate::update_engine::record_refused_run(
                                    crate::update_engine::is_continuation(runtime),
                                    &rest,
                                    runtime.state_home(),
                                    &error,
                                    waited,
                                );
                            }
                            // A signal that ended the wait owns the status.
                            return crate::cancellation::check().map_or_else(
                                |signal| signal.status(),
                                |()| crate::update_lock::EXIT_LOCK_BUSY,
                            );
                        }
                        Err(error) => {
                            // An inspection whose lock cannot even be
                            // opened (a blocked state directory, a
                            // filesystem without flock) still runs:
                            // doctor and test are the tools for a
                            // broken account, and a mutation in that
                            // state fails closed on its own lock.
                            // Mutations never fail open.
                            if mode == crate::update_lock::OperationMode::Shared {
                                None
                            } else {
                                let _ = writeln!(stderr, "dot: {error}");
                                return EXIT_ERROR;
                            }
                        }
                    }
                }
                None => None,
            };
            let config = match crate::startup::check(runtime) {
                Ok(config) => config,
                Err(failure) => {
                    let _ = stderr.write_all(failure.line().as_bytes());
                    let _ = stderr.write_all(b"\n");
                    return failure.code();
                }
            };
            // Warn about ignored config keys once per invocation, here at
            // the invocation boundary. `update` warns after taking its lock
            // instead (`update_run::run`), so a cron run that finds the lock
            // busy exits 75 quietly and `update --help` prints only usage.
            // Mid-run reloads (after a base pull, before finalize, after a
            // provider re-exec) report only new likely typos (see
            // `update_engine::warn_reloaded_keys`): in the usual skew a pull
            // brings a key and the same run's Tools stage installs the Dot
            // that knows it, so a key without a suggestion warns only if it
            // outlives the run, at the next invocation (`--cron` included).
            // Init's post-clone reload adds keys the clone brought (see
            // `init_config`). Doctor reports the keys as findings instead.
            if !matches!(selected, Command::Doctor | Command::Update) {
                for unknown in &config.unknown_keys {
                    let _ = writeln!(stderr, "{}", unknown.warning());
                }
            }
            if let Err(interrupted) = crate::cancellation::check() {
                return interrupted.status();
            }
            let identity = if selected == Command::Init {
                crate::repos_base::select_for_init(runtime, &home, &state, &mut stderr)
            } else {
                crate::repos_base::select(runtime, &home, &state, &mut stderr)
            };
            if identity.is_err() {
                return EXIT_ERROR;
            }
            if let Err(interrupted) = crate::cancellation::check() {
                return interrupted.status();
            }

            let mut failed = false;
            let code = match command {
                b"" | b"help" | b"-h" | b"--help" | b"version" | b"--version" => {
                    unreachable!()
                }
                // `main.sh` loads config and the runtime before dispatch, so
                // everything else is `dot_command_dispatch` (`commands.sh`).
                other => match selected {
                    Command::Cron => run_cron(&mut stdout, &mut failed),
                    Command::Update => {
                        run_update(runtime, &config, &rest, waited, &mut stdout, &mut stderr)
                    }
                    Command::Init => {
                        let raw: Vec<Vec<u8>> = rest.iter().map(argv_bytes).collect();
                        run_init(
                            runtime,
                            &config.unknown_keys,
                            &raw,
                            &mut stdout,
                            &mut stderr,
                            &mut failed,
                        )
                    }
                    command
                    @ (Command::Fetch | Command::Push | Command::Status | Command::Diff) => {
                        run_repos(runtime, &config, command, &rest, &mut stdout, &mut stderr)
                    }
                    Command::Doctor => {
                        let mut streams = crate::app::Streams::new(&mut stdout, &mut stderr);
                        crate::doctor::run(runtime, &mut streams)
                    }
                    Command::Test => crate::test_command::run(
                        runtime,
                        &rest,
                        &mut crate::app::Streams::new(&mut stdout, &mut stderr),
                    ),
                    Command::Unknown => {
                        // A closed stderr here leaves nothing to report to; the
                        // exit code still carries the failure.
                        let _ = stderr.write_all(b"dot: unknown command: ");
                        let _ = stderr.write_all(other);
                        let _ = stderr.write_all(b"\n");
                        EXIT_ERROR
                    }
                },
            };
            // A closed pipe must not report success for undelivered output.
            // (The shell dies on SIGPIPE; Rust reports failure via exit code —
            // same signal to the caller, different mechanism, pinned by test.)
            if failed { EXIT_ERROR } else { code }
        })()
    };
    signals.finish(code)
}

/// The [`Command::Update`] arm: parse the leading flags
/// through the sequencer kernel, apply the shell loop's exports,
/// then run the update end to end and report its exit code (`0` on
/// success).
///
/// `_dot_update` (`lib/dot/update.sh`) consumes `--cron --quiet
/// -f`/`--force -v`/`--verbose` up front — exporting the
/// quiet/force/verbose pairs and unsetting `DOT_OVERLAY_LINKS_FROZEN`
/// — before the repo sync and finalize steps run. This arm hands the
/// residue to [`update_run::run`](crate::update_run::run): native lock plus
/// the native engine.
fn run_update(
    runtime: &crate::app::Runtime,
    config: &crate::config::Config,
    args: &[OsString],
    waited: std::time::Duration,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let raw: Vec<Vec<u8>> = args.iter().map(argv_bytes).collect();
    let refs: Vec<&[u8]> = raw.iter().map(Vec::as_slice).collect();
    // Help returns before the update lock or any convergence step.
    if crate::update::help_requested(&refs) {
        return if stdout.write_all(crate::update::USAGE.as_bytes()).is_err() {
            EXIT_ERROR
        } else {
            EXIT_SUCCESS
        };
    }
    let parsed = crate::update::parse_update_flags(&refs);
    // The shell exports these values before the engine runs. Keep that
    // behavior inside this invocation's child environment instead of
    // publishing transient command state to other callers in this process.
    let mut env = runtime.env().clone();
    env.remove(OsStr::new("DOT_OVERLAY_LINKS_FROZEN"));
    // On top of what an earlier process of this run waited.
    let waited = crate::update_engine::waited_seconds(&env) + waited.as_secs();
    env.insert(
        OsString::from(crate::update_engine::WAITED_ENV),
        OsString::from(waited.to_string()),
    );
    if parsed.quiet {
        env.insert(OsString::from("DOT_QUIET"), OsString::from("1"));
        env.insert(OsString::from("SHDEPS_QUIET"), OsString::from("1"));
    }
    if parsed.force {
        // No synthesized SHDEPS_FORCE: it is the installer's bootstrap
        // freshness request, and exporting it to every child made
        // hooks reinstall the healthy provider tree each forced run.
        // The provider coordinator passes force to the provider run
        // itself; an ambient SHDEPS_FORCE from the caller is preserved.
        env.insert(OsString::from("DOT_FORCE"), OsString::from("1"));
    }
    if parsed.verbose {
        env.insert(OsString::from("DOT_VERBOSE"), OsString::from("1"));
        env.insert(OsString::from("SHDEPS_LOG_LEVEL"), OsString::from("2"));
    }
    // Preserve the kernel's ordinary codes (`0`, `1`, `2`, `75`, and the
    // strict-path `125`) and its trusted provider cancellation codes
    // (`129`, `130`, `131`, and `143`) across the typed stream boundary.
    // A locally handled signal still wins in `finish` with the
    // corresponding `128 + signal` status.
    crate::update_run::run(
        runtime,
        config,
        &env,
        crate::update_run::Request { args },
        stdout,
        stderr,
    )
}

/// The [`Command::Cron`] arm: `crontab -l`, falling back to the
/// shell's `no crontab installed` line.
///
/// Fully owned here — the shell arm calls no kernel, so there is no
/// neighboring implementation to wait for:
/// `crontab -l 2>/dev/null || printf '  no crontab installed\n'`.
/// A missing `crontab` binary fails the spawn exactly like the
/// shell's `127` feeds the `||`, and crontab diagnostics are dropped
/// on both sides (the shell's `2>/dev/null`; here by capturing and
/// ignoring stderr). A clean listing, a missing crontab, and even a
/// timed-out or unspawnable probe report [`EXIT_SUCCESS`] — only
/// undelivered output flips `failed`, which [`run`] turns into
/// [`EXIT_ERROR`] like the other arms — but an interrupted listing
/// reports `128 + signal`, an unverifiable cleanup reports `125`,
/// and a capture-limit breach reports [`EXIT_ERROR`].
fn run_cron(stdout: &mut dyn Write, failed: &mut bool) -> i32 {
    let mut command = std::process::Command::new("crontab");
    command.arg("-l");
    let listed = crate::cleanup::run_session_output_typed(
        command,
        None,
        crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
        crate::cleanup::LingerPolicy::Strict,
    );
    let show: Vec<u8> = match listed {
        Ok(output) if output.status.success() => output.stdout,
        Err(crate::cleanup::SessionOutputError::Interrupted(signal)) => return 128 + signal,
        Err(crate::cleanup::SessionOutputError::CleanupIncomplete) => {
            return crate::cleanup::CLEANUP_INCOMPLETE_STATUS;
        }
        Err(crate::cleanup::SessionOutputError::CaptureLimit) => return EXIT_ERROR,
        _ => b"  no crontab installed\n".to_vec(),
    };
    if stdout.write_all(&show).is_err() {
        *failed = true;
    }
    EXIT_SUCCESS
}

/// The [`Command::Init`] arm: `dot_init_command "$@"` through
/// [`init_client_command::run`].
///
/// Runtime inputs are read here — the dispatcher is the engine
/// boundary, so command modules receive explicit parameters (its
/// [`CommandEnv`][init_client_command::CommandEnv]).
/// Effect-free helpers run as the real ports inside the module; the
/// network default-branch probe binds its ported helper with a
/// `TMPDIR` scratch, and the resume, rollback, and fresh-tail steps
/// bind the production wiring
/// ([`init_client_engine::Production`]). Convergence calls the native
/// update application service directly while the init operation lock
/// remains held; it never recursively invokes the CLI.
/// The arm reports the kernel's own code, matching the production
/// process under `set -euo pipefail` (pinned against `bin/dot`;
/// see the [`Command::Init`] contract).
fn run_init(
    runtime: &crate::app::Runtime,
    warned: &[crate::config::UnknownKey],
    args: &[Vec<u8>],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    failed: &mut bool,
) -> i32 {
    let home = runtime
        .value("HOME")
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let xdg_state_home = runtime
        .value("XDG_STATE_HOME")
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let skip_provider = runtime
        .value("DOT_INIT_SKIP_PROVIDER")
        .and_then(OsStr::to_str);
    // The command gate already rejected every spelling but `0` and
    // `1` before the engine runs; anything else never reaches it.
    let skip_provider_flag = skip_provider
        .filter(|value| !value.is_empty())
        .unwrap_or("0")
        == "1";
    let source_root = runtime.source_root();
    let scratch = runtime
        .value("TMPDIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    // The shell inherits its working directory; a deleted one can
    // never serve the reserved probe, so fall back to the client
    // root there (fail closed on the lookup, never on the run).
    let cwd = runtime.cwd();
    let remote_default_branch =
        |url: &str| -> Option<String> { identity::remote_default_branch(url, &scratch) };
    let log = crate::log::Log::new(false, false);
    let guard = if init_needs_lock(args) {
        match crate::update_lock::acquire(runtime.state_home(), false, &log, None, stderr) {
            Ok(guard) => Some(guard),
            Err(Error::LockBusy { .. }) => return crate::update_lock::EXIT_LOCK_BUSY,
            Err(error) => {
                let _ = writeln!(stderr, "dot: {error}");
                return EXIT_ERROR;
            }
        }
    } else {
        None
    };
    let mut update_env = runtime.env().clone();
    if let Some(guard) = &guard {
        update_env.insert(
            OsString::from("DOT_UPDATE_LOCK_TOKEN"),
            OsString::from(guard.token()),
        );
    }
    let converge_stdout = std::cell::RefCell::new(Vec::new());
    let converge_stderr = std::cell::RefCell::new(Vec::new());
    let converge_called = std::cell::Cell::new(false);
    let resume_converge_failed = std::cell::Cell::new(false);
    let incomplete = std::cell::RefCell::new(Vec::new());
    // Keys already warned about at the command boundary; convergence
    // adds any that arrived with the cloned repository.
    let warned_keys = std::cell::RefCell::new(
        warned
            .iter()
            .map(|unknown| unknown.key.clone())
            .collect::<Vec<_>>(),
    );
    let converge = || -> Result<(), Error> {
        converge_called.set(true);
        let mut out = converge_stdout.borrow_mut();
        let mut err = converge_stderr.borrow_mut();
        let config = init_config(runtime, &mut warned_keys.borrow_mut(), &mut *err)?;
        let mut streams = crate::app::Streams::new(&mut *out, &mut *err);
        let code = crate::update_engine::run_update(
            runtime,
            &crate::update_engine::UpdateRequest {
                caller: crate::update_engine::Caller::Init,
                config: &config,
                env: &update_env,
                args: &[],
                state_home: runtime.state_home(),
            },
            &mut streams,
        );
        if code == EXIT_SUCCESS {
            Ok(())
        } else {
            Err(Error::Command {
                command: "native init convergence".to_string(),
                status: Some(format!("exit status: {code}")),
            })
        }
    };
    let production = init_client_engine::Production::new(
        init_client_engine::EngineCtx {
            home,
            xdg_state_home,
            source_root,
            skip_provider: skip_provider_flag,
            shdeps_update_policy: runtime
                .value("DOT_SHDEPS_UPDATE_POLICY")
                .and_then(OsStr::to_str),
            cwd,
        },
        &converge,
    );
    let resume =
        |transaction: &Path, record: &Path, journal: &TransactionRecord| -> Result<(), Error> {
            let result = production.resume(transaction, record, journal);
            if result.is_err() && converge_called.get() {
                resume_converge_failed.set(true);
            }
            result
        };
    let rollback = |at: &Path| -> Result<(), Error> { production.rollback(at) };
    // A fresh run that fails after publishing its transaction leaves the
    // initialization unfinished; say so, and how to finish it, after
    // everything else the run printed.
    let fresh = |inputs: &init_client_command::FreshInputs| -> init_client_command::InitReport {
        let report = production.run_fresh(inputs);
        if report.code != 0 {
            *incomplete.borrow_mut() = production.incomplete_notice().unwrap_or_default();
        }
        report
    };
    let env = init_client_command::CommandEnv {
        home,
        xdg_state_home,
        skip_provider,
        source_root,
    };
    let engine = init_client_command::CommandEngine {
        remote_default_branch: &remote_default_branch,
        resume: &resume,
        rollback: &rollback,
        fresh: &fresh,
    };
    let report = init_client_command::run(&env, &engine, args);
    if write_init_output(
        stdout,
        stderr,
        &report,
        &converge_stdout.into_inner(),
        &converge_stderr.into_inner(),
        resume_converge_failed.get(),
        &incomplete.into_inner(),
    )
    .is_err()
    {
        *failed = true;
    }
    if let Some(guard) = guard {
        guard.release(&log, stderr);
    }
    report.code
}

/// Reload configuration after init publishes the candidate worktree. The
/// Runtime freezes environment, not files, so this sees configuration cloned
/// after process startup just like `dot_config_load` in the shell path.
///
/// The command-boundary warning saw only the pre-init file, so this warns
/// about unknown keys the cloned repository brought, skipping (and then
/// recording) every key in `warned` to keep one warning per key.
fn init_config(
    runtime: &crate::app::Runtime,
    warned: &mut Vec<String>,
    stderr: &mut dyn Write,
) -> Result<crate::config::Config, Error> {
    let config = crate::startup::check(runtime).map_err(|failure| {
        let _ = stderr.write_all(failure.line().as_bytes());
        let _ = stderr.write_all(b"\n");
        Error::Command {
            command: "native init configuration reload".to_string(),
            status: Some(format!("exit status: {}", failure.code())),
        }
    })?;
    for unknown in &config.unknown_keys {
        if !warned.contains(&unknown.key) {
            let _ = writeln!(stderr, "{}", unknown.warning());
            warned.push(unknown.key.clone());
        }
    }
    Ok(config)
}

/// Emit init and convergence streams in execution order. A resumed
/// transaction prints the update failure before its wrapper diagnostic;
/// fresh and completed paths contain only pre-convergence init output.
/// `incomplete` (empty unless a fresh run failed after publishing its
/// transaction) closes stderr: it explains everything above it.
fn write_init_output(
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    report: &init_client_command::InitReport,
    converge_stdout: &[u8],
    converge_stderr: &[u8],
    resume_converge_failed: bool,
    incomplete: &[u8],
) -> std::io::Result<()> {
    stdout.write_all(&report.stdout)?;
    stdout.write_all(converge_stdout)?;
    if resume_converge_failed {
        stderr.write_all(converge_stderr)?;
        stderr.write_all(&report.stderr)?;
    } else {
        stderr.write_all(&report.stderr)?;
        stderr.write_all(converge_stderr)?;
    }
    stderr.write_all(incomplete)
}

pub(crate) fn base_from_values(
    home: &str,
    topology_value: Option<&str>,
    git_dir_value: Option<&str>,
) -> crate::repos_base::Base {
    let topology = match topology_value {
        Some("separate") => crate::repos_base::Topology::Separate,
        Some("ordinary") => crate::repos_base::Topology::Ordinary,
        _ => crate::repos_base::Topology::Missing,
    };
    let git_dir = git_dir_value
        .filter(|dir| !dir.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{home}/.dotfiles"));
    crate::repos_base::Base {
        topology,
        client_git_dir: git_dir,
        home: home.to_string(),
    }
}

/// The [`Command::Fetch`], [`Command::Push`], [`Command::Status`],
/// and [`Command::Diff`] arms: `_dot_resolve_overlays fetch` for
/// fetch, `inspect` for the rest (`|| return 1`), then the matching
/// [`crate::repos_commands`] kernel over `"$@"`.
///
/// The dispatcher text ignores the kernel status (`return "$rc"`
/// with `rc=0`), but production runs under `set -euo pipefail`, so
/// a failing kernel exits the process with its own code before the
/// dispatcher resumes — the arm reports the kernel's code directly
/// (the [`Command::Init`] precedent, pinned against `bin/dot`).
///
/// Runtime inputs are read here — the dispatcher is the engine
/// boundary, so kernel modules receive explicit parameters. Resolution diagnostics replay
/// the shell's stderr (collected warnings plus the failure line,
/// when the shell prints one); kernel headers go to `stdout`,
/// overlay push warnings to `stderr`, and git's own output streams
/// to the terminal through the kernel, exactly like the shell's
/// inherited stdio. Color follows fd 1 (`[[ -t 1 ]]`), not the
/// injected stream, so piped runs stay byte-identical on both
/// sides. Extra arguments pass through to `git` verbatim.
fn run_repos(
    runtime: &crate::app::Runtime,
    config: &crate::config::Config,
    command: Command,
    args: &[OsString],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    run_repos_inner(runtime, config, command, args, stdout, stderr)
}

fn run_repos_inner(
    runtime: &crate::app::Runtime,
    config: &crate::config::Config,
    command: Command,
    args: &[OsString],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    if !matches!(
        command,
        Command::Fetch | Command::Push | Command::Status | Command::Diff
    ) {
        return EXIT_ERROR;
    }
    let mode = if command == Command::Fetch {
        "fetch"
    } else {
        "inspect"
    };
    let home = runtime
        .value("HOME")
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let prefix = runtime.value("PREFIX").unwrap_or_default();
    let prefix = prefix.to_string_lossy();
    let state_home = runtime.state_home().to_string_lossy();
    let base = match crate::repos_base::select(runtime, home, &state_home, stderr) {
        Ok(base) => base,
        Err(()) => return EXIT_ERROR,
    };
    let inputs = crate::overlays::ResolveInputs {
        home: home.to_string(),
        xdg_config: runtime
            .value("XDG_CONFIG_HOME")
            .and_then(OsStr::to_str)
            .unwrap_or_default()
            .to_string(),
        discovery_silent: runtime.value("DOT_OVERLAY_DISCOVERY_SILENT") == Some(OsStr::new("1")),
        default_profile: Some(config.default_profile.clone()),
        user: crate::profiles::current_user(),
        host: crate::platform::detect_host().ok(),
        platform: crate::platform::detect_platform().ok(),
        termux: !prefix.is_empty() && prefix.contains("/com.termux/"),
        euid: match crate::temp::current_uid() {
            Some(uid) => uid,
            None => return EXIT_ERROR,
        },
    };
    let mut state = crate::overlays::State::default();
    let mut profiles = crate::profiles::State::default();
    let resolved = crate::overlays::resolve(&mut state, &mut profiles, mode, &inputs);
    // Keys from a newer Dot changed what this command sees (a skipped
    // selector or overlay), so say so, like the config boundary does.
    for key in crate::overlays::unknown_keys(&state, &profiles) {
        let _ = writeln!(stderr, "{}", key.warning());
    }
    if let Err(error) = resolved {
        for warning in &state.warnings {
            let _ = writeln!(stderr, "{warning}");
        }
        let rendered = error.to_string();
        if !rendered.is_empty() {
            let _ = writeln!(stderr, "{rendered}");
        }
        return EXIT_ERROR;
    }
    // The shell checks `[[ -t 1 && -z ${NO_COLOR:-} ]]` on the real
    // fd 1; the injected stream may be a capture buffer, so color
    // follows the process stdout instead.
    let log = crate::log::Log::from_env(
        std::io::stdout().is_terminal(),
        runtime.value("NO_COLOR").and_then(OsStr::to_str),
        runtime.value("DOT_QUIET").and_then(OsStr::to_str),
    );
    match command {
        Command::Fetch => {
            // The shell pays the same fork (`mask=$(umask)`); the
            // fallback is unreachable without a working `sh`, where
            // git is gone too.
            let mask =
                crate::startup::ensure_umask_ceiling(crate::temp::read_umask().unwrap_or(0o022));
            crate::repos_commands::fetch_all(&log, stdout, &base, &state.overlays, home, args, mask)
        }
        Command::Push => crate::repos_commands::push_all(
            &log,
            stdout,
            stderr,
            &base,
            &state.overlays,
            home,
            args,
        ),
        Command::Status => {
            crate::repos_commands::status_all(&log, stdout, &base, &state.overlays, home, args)
        }
        Command::Diff => {
            crate::repos_commands::diff_all(&log, stdout, &base, &state.overlays, home, args)
        }
        // Decided above; kept as generic failure, never a panic
        // (panics would break the stderr byte contract).
        _ => EXIT_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn run_owned(owned: Vec<OsString>) -> (i32, Vec<u8>, Vec<u8>) {
        let home = dot_test_support::TempDir::new("cli-unit-init-home").expect("home");
        let state = dot_test_support::TempDir::new("cli-unit-init-state").expect("state");
        let env = BTreeMap::from([
            (
                OsString::from("HOME"),
                home.path().as_os_str().to_os_string(),
            ),
            (
                OsString::from("XDG_STATE_HOME"),
                state.path().as_os_str().to_os_string(),
            ),
            (
                OsString::from("DOT_SOURCE_ROOT"),
                OsString::from(env!("CARGO_MANIFEST_DIR")),
            ),
            (
                OsString::from("PATH"),
                std::env::var_os("PATH").expect("test PATH"),
            ),
        ]);
        let runtime = crate::app::Runtime::from_env(&env, home.path()).expect("runtime");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_runtime(&runtime, &owned, &mut out, &mut err);
        (code, out, err)
    }

    fn run_text(args: &[&str]) -> (i32, String, String) {
        let owned: Vec<OsString> = args.iter().map(OsString::from).collect();
        let (code, out, err) = run_owned(owned);
        (
            code,
            String::from_utf8(out).expect("stdout is UTF-8"),
            String::from_utf8(err).expect("stderr is UTF-8"),
        )
    }

    fn run_init_text(args: &[&str]) -> (i32, String, String) {
        run_text(args)
    }

    #[test]
    fn no_command_prints_help_successfully() {
        let (code, out, err) = run_text(&[]);
        assert_eq!(code, EXIT_SUCCESS);
        assert_eq!(out, HELP);
        assert!(err.is_empty());
    }

    #[test]
    fn help_flags_print_help_successfully() {
        for flag in ["help", "-h", "--help"] {
            let (code, out, err) = run_text(&[flag]);
            assert_eq!(code, EXIT_SUCCESS, "flag: {flag}");
            assert_eq!(out, HELP, "flag: {flag}");
            assert!(err.is_empty(), "flag: {flag}");
        }
    }

    #[test]
    fn help_ignores_trailing_args_like_shell() {
        let (code, out, _) = run_text(&["help", "update", "--verbose"]);
        assert_eq!(code, EXIT_SUCCESS);
        assert_eq!(out, HELP);
    }

    #[test]
    fn version_prints_single_line_to_stdout() {
        let (code, out, err) = run_text(&["version"]);
        assert_eq!(code, EXIT_SUCCESS);
        assert_eq!(out, format!("{}\n", version::version_line()));
        assert!(err.is_empty());
    }

    #[test]
    fn unknown_command_fails_on_stderr() {
        let (code, out, err) = run_text(&["frobnicate"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(out.is_empty());
        assert_eq!(err, "dot: unknown command: frobnicate\n");
    }

    #[test]
    fn explicit_empty_command_means_help() {
        // Distinct from no-arg only at the argv level (`$1` set-but-empty
        // hits the same `${1:-help}` default); pinned so a future
        // refactor cannot turn it into "unknown command".
        let (code, out, err) = run_text(&[""]);
        assert_eq!(code, EXIT_SUCCESS);
        assert_eq!(out, HELP);
        assert!(err.is_empty());
    }

    #[test]
    fn closed_stdout_reports_failure_not_success() {
        struct Failing;
        impl std::io::Write for Failing {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "closed",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let owned = vec![OsString::from("help")];
        let mut err = Vec::new();
        let code = run(owned, &mut Failing, &mut err);
        assert_eq!(code, EXIT_ERROR);
    }

    #[test]
    fn dispatch_names_every_shell_arm() {
        // One entry per `case` arm in `lib/dot/commands.sh`; `pull`
        // recurses into the `update` arm, so both names decide `Update`.
        let cases: &[(&[u8], Command)] = &[
            (b"update", Command::Update),
            (b"pull", Command::Update),
            (b"fetch", Command::Fetch),
            (b"push", Command::Push),
            (b"status", Command::Status),
            (b"diff", Command::Diff),
            (b"cron", Command::Cron),
            (b"doctor", Command::Doctor),
            (b"test", Command::Test),
            (b"init", Command::Init),
            (b"frobnicate", Command::Unknown),
        ];
        for (name, expected) in cases {
            assert_eq!(dispatch(name), *expected, "command: {name:?}");
        }
    }

    #[test]
    fn dispatch_matches_bytes_like_shell_case() {
        // The shell `case` is byte-exact and case-sensitive
        // (`shopt -u nocasematch` in `bin/dot`): near-misses are
        // unknown, never folded onto a known command.
        for name in [
            b"Update".as_slice(),
            b"UPDATE".as_slice(),
            b" update".as_slice(),
            b"update ".as_slice(),
            b"updat".as_slice(),
            b"updates".as_slice(),
            b"--help".as_slice(),
            b"help".as_slice(),
            b"version".as_slice(),
            b"".as_slice(),
        ] {
            assert_eq!(dispatch(name), Command::Unknown, "command: {name:?}");
        }
    }

    #[test]
    fn init_lock_skips_only_status_and_help_flags() {
        // Mirrors the `init` arm's nested `case ${1:-}`: the three
        // read-only probes skip the lock, while any other first
        // argument — including none at all — acquires it.
        for flag in [
            b"--status".as_slice(),
            b"--help".as_slice(),
            b"-h".as_slice(),
        ] {
            assert!(!init_acquires_lock(Some(flag)), "flag: {flag:?}");
        }
        assert!(init_acquires_lock(None));
        for arg in [b"".as_slice(), b"--other".as_slice(), b"update".as_slice()] {
            assert!(init_acquires_lock(Some(arg)), "arg: {arg:?}");
        }
    }

    #[test]
    fn init_lock_follows_the_mode_the_arguments_select() {
        let words = |argv: &[&str]| {
            argv.iter()
                .map(|w| w.as_bytes().to_vec())
                .collect::<Vec<_>>()
        };
        // The last mode flag wins, so these roll back or run, and need the
        // lock `dot update` and every other `dot init` take.
        for argv in [
            &["--status", "--rollback"][..],
            &["--status", "--rollback", "--status", "--rollback"],
        ] {
            assert!(init_needs_lock(&words(argv)), "argv: {argv:?}");
        }
        // Read-only and refused command lines keep the first-argument rule.
        for argv in [
            &["--status"][..],
            &["--help"],
            &["--status", "--help", "--rollback"],
            &["-h", "--rollback"],
            &["--status", "origin"],
            &["--status", "--rollback", "origin"],
            &["--status", "--rollback", "--branch", "main"],
        ] {
            assert!(!init_needs_lock(&words(argv)), "argv: {argv:?}");
        }
        for argv in [&[][..], &["--rollback"], &["--yes", "origin"], &["--bogus"]] {
            assert!(init_needs_lock(&words(argv)), "argv: {argv:?}");
        }
    }

    #[test]
    fn base_from_values_honors_model_publication() {
        // The `model.sh` publication read at the dispatcher boundary:
        // known topologies pass through, anything else (unset,
        // `missing`, foreign) reads as missing, and an empty git dir
        // falls back to `$HOME/.dotfiles` like `${VAR:-...}`.
        let cases: &[(
            Option<&str>,
            Option<&str>,
            crate::repos_base::Topology,
            &str,
        )] = &[
            (
                Some("separate"),
                Some("/h/.dotfiles"),
                crate::repos_base::Topology::Separate,
                "/h/.dotfiles",
            ),
            (
                Some("ordinary"),
                Some("/h/.git"),
                crate::repos_base::Topology::Ordinary,
                "/h/.git",
            ),
            (
                None,
                None,
                crate::repos_base::Topology::Missing,
                "/h/.dotfiles",
            ),
            (
                Some("missing"),
                None,
                crate::repos_base::Topology::Missing,
                "/h/.dotfiles",
            ),
            (
                Some("bogus"),
                Some("/h/.git"),
                crate::repos_base::Topology::Missing,
                "/h/.git",
            ),
            (
                Some("separate"),
                Some(""),
                crate::repos_base::Topology::Separate,
                "/h/.dotfiles",
            ),
            (
                Some("separate"),
                None,
                crate::repos_base::Topology::Separate,
                "/h/.dotfiles",
            ),
        ];
        let mut observed = Vec::new();
        for (topology, git_dir, _, _) in cases {
            let base = base_from_values("/h", *topology, *git_dir);
            observed.push((base.topology, base.client_git_dir, base.home));
        }
        for (index, (_, _, want_topology, want_git_dir)) in cases.iter().enumerate() {
            let (got_topology, got_git_dir, got_home) = &observed[index];
            assert_eq!(got_topology, want_topology, "case: {index}");
            assert_eq!(got_git_dir, want_git_dir, "case: {index}");
            assert_eq!(got_home, "/h", "case: {index}");
        }
    }

    #[test]
    fn init_help_drives_usage_successfully() {
        // Wired slice: `init --help` prints the init usage (not the
        // dispatcher help, not "not yet implemented"). These paths
        // never consult process environment values, so they stay
        // deterministic in-process.
        for argv in [vec!["init", "--help"], vec!["init", "-h"]] {
            let (code, out, err) = run_text(&argv);
            assert_eq!(code, EXIT_SUCCESS, "argv: {argv:?}");
            assert_eq!(
                out,
                String::from_utf8(crate::init_client_adopt::usage()).expect("usage UTF-8"),
                "argv: {argv:?}"
            );
            assert!(err.is_empty(), "argv: {argv:?}");
        }
    }

    #[test]
    fn init_unknown_option_reports_with_kernel_code() {
        // The kernel's own code crosses the dispatcher: production
        // runs under `set -euo pipefail`, so the shell exits `1`
        // inside `_dot_init_error` (pinned against `bin/dot`), and
        // so does this arm — never the dispatcher's ignore-status
        // default, never the interim text.
        let (code, out, err) = run_init_text(&["init", "--bogus"]);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert_eq!(err, "dot init: unknown option: --bogus\n");
    }

    #[test]
    fn init_identity_failure_reports_with_kernel_code() {
        // Past parsing, the first resolvable failure also crosses
        // with its code (identity here; the fresh tail stays
        // interim).
        let (code, out, err) = run_init_text(&["init", "--branch", "main", "notaurl"]);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert_eq!(err, "dot init: unsupported repository URL: notaurl\n");
    }

    #[test]
    fn resume_convergence_failure_preserves_stderr_execution_order() {
        let report = init_client_command::InitReport {
            stdout: Vec::new(),
            stderr: b"dot init: initialization is incomplete\n".to_vec(),
            code: 1,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        write_init_output(
            &mut out,
            &mut err,
            &report,
            b"update stdout\n",
            b"update failed\n",
            true,
            b"",
        )
        .expect("write ordered streams");
        assert_eq!(out, b"update stdout\n");
        assert_eq!(
            err,
            b"update failed\ndot init: initialization is incomplete\n"
        );
    }

    #[test]
    fn fresh_convergence_failure_names_the_unfinished_init_last() {
        let report = init_client_command::InitReport {
            stdout: Vec::new(),
            stderr: b"dot init plan:\n".to_vec(),
            code: 1,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        write_init_output(
            &mut out,
            &mut err,
            &report,
            b"",
            b"update failed\n",
            false,
            b"dot init: initialization is incomplete\n",
        )
        .expect("write ordered streams");
        assert_eq!(
            err,
            b"dot init plan:\nupdate failed\ndot init: initialization is incomplete\n"
        );
    }

    #[test]
    fn init_convergence_reloads_config_created_after_runtime_capture() {
        let home = dot_test_support::TempDir::new("cli-init-config-home").expect("home");
        let state = dot_test_support::TempDir::new("cli-init-config-state").expect("state");
        let env = BTreeMap::from([
            (
                OsString::from("HOME"),
                home.path().as_os_str().to_os_string(),
            ),
            (
                OsString::from("XDG_STATE_HOME"),
                state.path().as_os_str().to_os_string(),
            ),
        ]);
        let runtime = crate::app::Runtime::from_env(&env, home.path()).expect("runtime");
        let config_dir = home.path().join(".config/dot");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::write(
            config_dir.join("config"),
            b"version=1\ndependency_provider=shdeps\n",
        )
        .expect("post-capture config");

        let mut err = Vec::new();
        let config =
            init_config(&runtime, &mut Vec::new(), &mut err).expect("reload cloned config");
        assert_eq!(config.provider, crate::config::Provider::Shdeps);
        assert!(err.is_empty());
    }

    #[test]
    fn init_convergence_warns_once_about_keys_the_clone_brought() {
        // The boundary warning only saw the pre-init file; keys arriving
        // with the cloned repository warn at the reload, once each, and
        // a key the boundary already reported stays quiet.
        let home = dot_test_support::TempDir::new("cli-init-unknown-home").expect("home");
        let state = dot_test_support::TempDir::new("cli-init-unknown-state").expect("state");
        let env = BTreeMap::from([
            (
                OsString::from("HOME"),
                home.path().as_os_str().to_os_string(),
            ),
            (
                OsString::from("XDG_STATE_HOME"),
                state.path().as_os_str().to_os_string(),
            ),
        ]);
        let runtime = crate::app::Runtime::from_env(&env, home.path()).expect("runtime");
        let config_dir = home.path().join(".config/dot");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::write(
            config_dir.join("config"),
            b"version=1\nold_key=1\nfuture_key=1\n",
        )
        .expect("cloned config");

        let mut warned = vec!["old_key".to_string()];
        let mut err = Vec::new();
        init_config(&runtime, &mut warned, &mut err).expect("reload cloned config");
        init_config(&runtime, &mut warned, &mut err).expect("reload again");
        assert_eq!(
            String::from_utf8_lossy(&err),
            "dot: config: warning: unknown key 'future_key' ignored (newer dot?)\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_command_echoes_raw_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let raw = vec![0x66, 0x6F, 0xFF, 0x62]; // "fo\xFFb"
        let owned = vec![OsString::from_vec(raw.clone())];
        let (code, out, err) = run_owned(owned);
        assert_eq!(code, EXIT_ERROR);
        assert!(out.is_empty());
        let mut expected = b"dot: unknown command: ".to_vec();
        expected.extend_from_slice(&raw);
        expected.push(b'\n');
        assert_eq!(err, expected);
    }
}
