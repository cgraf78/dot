//! Native suite authority, discovery, arguments and presentation. The public
//! reporter/timeout executables remain external suite interfaces; this command
//! never sources the shell test engine.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::app::{Runtime, Streams};
use crate::test_suites::{filter_matches, is_valid_suite_identity, resolve_jobs, suite_label};

pub(crate) struct Options {
    pub(crate) parallel: bool,
    pub(crate) verbose: bool,
    pub(crate) jobs: usize,
    pub(crate) requested_jobs: OsString,
    pub(crate) color: bool,
    pub(crate) child_style: bool,
    pub(crate) ci: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Provider,
    Local,
    Extension,
}

impl Source {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Local => "local",
            Self::Extension => "extension",
        }
    }
}

/// Where a configuration home and an overlay's linked tree keep suites.
const TESTS: &str = ".local/lib/dotfiles/tests";

/// The caller stands in a checkout whose own suites do not run.
///
/// `dot test` picks up a linked worktree of the base repository, but neither
/// another clone of it nor a checkout of an overlay. Started from one of
/// those, a green run looks like a test of the changes there.
pub(crate) struct Bypassed {
    /// The directory whose suites run.
    pub(crate) running: PathBuf,
    /// The checkout's own suite directory.
    pub(crate) checkout: PathBuf,
    /// Whether the checkout is an overlay's, whose suites can run from there.
    /// A base repository's suites need its whole tree as the source home.
    pub(crate) overlay: bool,
}

/// What discovery found at a suite's path. Client suites are validated
/// during discovery and refuse the whole run when unsafe, so they are
/// always `Ready`. The provider suite is only judged when selected: a
/// plain client run must not fail because the provider corpus beside
/// the binary is absent or untrusted.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Discovery {
    /// Present and trusted at discovery; revalidated at launch.
    Ready,
    /// No file at the suite path. A release installation ships no
    /// provider corpus (`tests/run` exists only in a checkout), so the
    /// selected provider suite skips instead of failing as if it had
    /// changed after discovery.
    Absent,
    /// Present but not trusted at discovery.
    Unsafe,
}

pub(crate) struct Suite {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) source: Source,
    /// Whether the suite's header asks to start early in a parallel run.
    pub(crate) early: bool,
    pub(crate) discovery: Discovery,
}

pub(crate) struct Context<'a> {
    pub(crate) runtime: &'a Runtime,
    pub(crate) home: PathBuf,
    pub(crate) source_home: PathBuf,
    pub(crate) trust: crate::extension_trust::Inputs,
    pub(crate) overlays: Vec<String>,
    pub(crate) euid: u32,
    pub(crate) bypassed: Option<Bypassed>,
}

/// Run `dot test` from an immutable invocation snapshot.
pub(crate) fn run(runtime: &Runtime, args: &[OsString], streams: &mut Streams<'_>) -> i32 {
    match prepare(runtime, args, streams) {
        Ok(Some((context, options, suites))) => {
            crate::test_runner::run(&context, &options, &suites, streams)
        }
        Ok(None) => 0,
        Err((code, message)) => {
            if !message.is_empty() {
                let _ = writeln!(streams.stderr, "{message}");
            }
            code
        }
    }
}

type Failure = (i32, String);
type Prepared<'a> = Option<(Context<'a>, Options, Vec<Suite>)>;

fn prepare<'a>(
    runtime: &'a Runtime,
    args: &[OsString],
    streams: &mut Streams<'_>,
) -> Result<Prepared<'a>, Failure> {
    let config = crate::startup::check(runtime)
        .map_err(|failure| (failure.code(), failure.line().to_string()))?;
    let uid = crate::cleanup::euid();
    let home = canonical(runtime.home());
    let base = crate::repos_base::select(
        runtime,
        &home.to_string_lossy(),
        &runtime.state_home().to_string_lossy(),
        streams.stderr,
    )
    .map_err(|()| (1, String::new()))?;
    // Test differs from doctor: an inspect resolution failure gates all work.
    let mut overlays = crate::overlays::State::default();
    let mut profiles = crate::profiles::State::default();
    let prefix = text(runtime.value("PREFIX"));
    let inputs = crate::overlays::ResolveInputs {
        home: runtime.home().to_string_lossy().into_owned(),
        xdg_config: runtime.config_home().to_string_lossy().into_owned(),
        discovery_silent: false,
        default_profile: Some(config.default_profile.clone()),
        user: crate::profiles::current_user(),
        host: crate::platform::detect_host().ok(),
        platform: crate::platform::detect_platform().ok(),
        termux: prefix.contains("/com.termux/"),
        euid: uid,
    };
    let resolved = crate::overlays::resolve(&mut overlays, &mut profiles, "inspect", &inputs);
    for key in crate::overlays::unknown_keys(&overlays, &profiles) {
        let _ = writeln!(streams.stderr, "{}", key.warning());
    }
    if let Err(error) = resolved {
        for warning in &overlays.warnings {
            let _ = writeln!(streams.stderr, "{warning}");
        }
        return Err((1, error.to_string()));
    }
    let source_home = source_home(runtime, &home, &base)?;
    let mut parallel = true;
    let mut verbose = runtime.value("GITHUB_ACTIONS").is_some();
    let mut raw_jobs = runtime
        .value("DOT_TEST_JOBS")
        .unwrap_or_default()
        .to_os_string();
    let mut list = false;
    let mut filters = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_bytes() {
            b"-s" | b"--sequential" => parallel = false,
            b"-v" | b"--verbose" => verbose = true,
            b"-j" | b"--jobs" => {
                raw_jobs = args
                    .next()
                    .ok_or_else(|| (2, format!("missing value for {}", arg.to_string_lossy())))?
                    .clone()
            }
            b"-l" | b"--list" => list = true,
            b"-h" | b"--help" => {
                streams.stdout.write_all(b"usage: dot test [-s|--sequential] [-v|--verbose] [-j N|--jobs N] [-l|--list] [name ...]\n\nSet DOT_TEST_INCLUDE_PROVIDER=1 to include the provider suite in an\nunfiltered run. Select `dot` by name to run only the provider suite.\n\nOn Termux, suites run one at a time unless -j or DOT_TEST_JOBS names\na job count.\n").map_err(|_| (1, String::new()))?;
                return Ok(None);
            }
            raw if raw.starts_with(b"--jobs=") => {
                use std::os::unix::ffi::OsStringExt as _;
                raw_jobs = OsString::from_vec(raw[7..].to_vec());
            }
            raw if raw.starts_with(b"-") => {
                return Err((2, format!("unknown option: {}", arg.to_string_lossy())));
            }
            _ => filters.push(arg.to_string_lossy().into_owned()),
        }
    }
    let include_provider = match runtime
        .value("DOT_TEST_INCLUDE_PROVIDER")
        .unwrap_or(OsStr::new("0"))
        .as_bytes()
    {
        b"0" => false,
        b"1" => true,
        _ => return Err((2, "DOT_TEST_INCLUDE_PROVIDER must be 0 or 1".into())),
    };
    let extensions = config.extensions_dir.unwrap_or_default();
    let override_dir = runtime.value("DOT_TEST_TESTS_DIR");
    let tests = if let Some(dir) = override_dir {
        PathBuf::from(dir)
    } else if source_home != home {
        source_home.join(TESTS)
    } else {
        PathBuf::from(format!("{extensions}/tests"))
    };
    let mut context = Context {
        runtime,
        home: home.clone(),
        source_home,
        trust: crate::extension_trust::Inputs {
            euid: uid,
            home: home.to_string_lossy().into_owned(),
            extensions_dir: extensions,
            manifest: runtime
                .state_home()
                .join("dot/overlay-links")
                .to_string_lossy()
                .into_owned(),
        },
        overlays: overlays.overlays,
        euid: uid,
        bypassed: None,
    };
    let mut suites = Vec::new();
    if override_dir.is_none() {
        let mut suite = Suite {
            name: "dot".into(),
            path: runtime.source_root().join("tests/run"),
            source: Source::Provider,
            early: false,
            discovery: Discovery::Ready,
        };
        suite.discovery = match fs::symlink_metadata(&suite.path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Discovery::Absent,
            Ok(_) if valid(&context, &suite) => Discovery::Ready,
            _ => Discovery::Unsafe,
        };
        suites.push(suite);
    }
    if fs::symlink_metadata(&tests).is_ok() {
        let extension = override_dir.is_none() && context.source_home == home;
        let directory_ok = if extension {
            crate::extension_trust::root_validate(&context.trust.extensions_dir, uid)
                && crate::extension_trust::directory_validate(
                    &tests,
                    &context.trust.extensions_dir,
                    uid,
                )
        } else {
            fs::symlink_metadata(&tests).is_ok_and(|meta| meta.is_dir())
                && crate::extension_trust::directory_stat(&tests, uid)
        };
        if !directory_ok {
            return Err((
                1,
                format!(
                    "dot: unsafe test {} directory: {}",
                    if extension { "extension" } else { "suite" },
                    tests.display()
                ),
            ));
        }
        let mut paths: Vec<_> = fs::read_dir(&tests)
            .map_err(|_| {
                (
                    1,
                    format!("dot: unsafe test suite directory: {}", tests.display()),
                )
            })?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path.file_name().unwrap_or_default().as_bytes();
                !name.starts_with(b".") && name.ends_with(b"-test")
            })
            .collect();
        paths.sort();
        for path in paths {
            let source = if extension {
                Source::Extension
            } else {
                Source::Local
            };
            let file_name = path.file_name().unwrap_or_default().to_string_lossy();
            let name = file_name
                .strip_suffix("-test")
                .unwrap_or_default()
                .to_string();
            let suite = Suite {
                name,
                path,
                source,
                early: false,
                discovery: Discovery::Ready,
            };
            if !valid(&context, &suite) {
                return Err((
                    1,
                    format!(
                        "dot: unsafe test {}: {}",
                        if extension { "extension" } else { "suite" },
                        suite.path.display()
                    ),
                ));
            }
            if !executable(&suite.path) {
                return Err((
                    1,
                    format!(
                        "dot: test extension is not executable: {}",
                        suite.path.display()
                    ),
                ));
            }
            if !is_valid_suite_identity(&suite.name) {
                return Err((
                    1,
                    format!(
                        "dot: invalid or reserved test identity: {}",
                        suite.path.file_name().unwrap_or_default().to_string_lossy()
                    ),
                ));
            }
            suites.push(suite);
        }
    }
    if list {
        if suites.is_empty() {
            let _ = writeln!(streams.stdout);
        }
        for suite in suites {
            writeln!(streams.stdout, "{}", suite.name).map_err(|_| (1, String::new()))?;
        }
        return Ok(None);
    }
    // Judged on every discovered suite: a filter can select only another
    // repository's suites while the caller stands in the installed checkout.
    let bypassed = bypassed(runtime, [&home, &context.source_home], &tests, &suites);
    let unfiltered = filters.is_empty();
    if unfiltered {
        suites.retain(|suite| suite.source != Source::Provider || include_provider);
    } else {
        let mut selected = Vec::new();
        let mut seen = BTreeSet::new();
        for filter in filters {
            let mut matched = false;
            for (index, suite) in suites.iter().enumerate() {
                if filter_matches(&suite.name, &filter) {
                    matched = true;
                    if seen.insert(index) {
                        selected.push(index);
                    }
                }
            }
            if !matched {
                return Err((2, format!("unknown test: {filter}")));
            }
        }
        let mut available: BTreeMap<_, _> = suites.into_iter().enumerate().collect();
        suites = selected
            .into_iter()
            .filter_map(|index| available.remove(&index))
            .collect();
    }
    if parallel {
        for suite in &mut suites {
            suite.early = runs_early_path(&suite.path);
        }
        if unfiltered {
            suites.sort_by_key(|suite| !suite.early);
        }
    }
    if suites.is_empty() {
        return Err((1, format!("no tests found in {}", tests.display())));
    }
    if suites.iter().any(|suite| suite.source != Source::Provider) {
        context.bypassed = bypassed;
    }
    let jobs = resolve_jobs(
        &raw_jobs.to_string_lossy(),
        suites.len(),
        default_job_count(runtime),
    )
    .ok_or_else(|| {
        (
            2,
            format!("invalid jobs value: {}", raw_jobs.to_string_lossy()),
        )
    })?;
    let color = runtime.value("DOT_TEST_NO_COLOR") != Some(OsStr::new("1"));
    let options = Options {
        parallel,
        verbose,
        jobs,
        requested_jobs: raw_jobs,
        color,
        child_style: child_style(
            color,
            crate::ui::find_gum(&text(runtime.value("PATH"))).is_some(),
            streams.stdout_is_terminal(),
        ),
        ci: runtime.value("GITHUB_ACTIONS").is_some(),
    };
    Ok(Some((context, options, suites)))
}

pub(crate) fn valid(context: &Context<'_>, suite: &Suite) -> bool {
    match suite.source {
        Source::Provider => {
            suite.path == context.runtime.source_root().join("tests/run")
                && executable(&suite.path)
                && crate::extension_trust::file_stat(&suite.path, context.euid)
        }
        Source::Local => {
            fs::symlink_metadata(&suite.path).is_ok_and(|meta| meta.is_file())
                && executable(&suite.path)
                && crate::extension_trust::file_stat(&suite.path, context.euid)
        }
        Source::Extension => {
            crate::extension_trust::file_validate(&suite.path, &context.trust, &context.overlays)
        }
    }
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
}

fn runs_early_path(path: &Path) -> bool {
    fs::File::open(path)
        .map(std::io::BufReader::new)
        .and_then(crate::test_suites::runs_early_reader)
        .unwrap_or(false)
}

fn child_style(color: bool, has_gum: bool, stdout_terminal: bool) -> bool {
    color && (has_gum || stdout_terminal)
}

/// Worker count when neither `-j`/`--jobs` nor `DOT_TEST_JOBS` names one.
///
/// Termux defaults to one suite at a time. Android watches the processes
/// an app spawns, and a parallel `dot test` on a phone got the entire
/// Termux app killed partway through: every session and sshd with it,
/// even at two jobs, while sequential runs always finished. The phone
/// cannot run suites in parallel reliably, so the default must not try;
/// an explicit job count still wins, for hosts or settings (Android's
/// "Disable child process restrictions") where parallel runs survive.
/// Termux is detected the same way as everywhere else in dot, from
/// `PREFIX`, and the processor probe is skipped since it cannot matter.
fn default_job_count(runtime: &Runtime) -> u32 {
    if crate::platform::is_termux(&text(runtime.value("PREFIX"))) {
        return 1;
    }
    crate::test_suites::default_jobs(automatic_jobs(runtime).as_deref())
}

fn automatic_jobs(runtime: &Runtime) -> Option<String> {
    let mut count = probe(runtime, "getconf", &["_NPROCESSORS_ONLN"]);
    if count.as_deref().is_none_or(str::is_empty)
        && probe(runtime, "uname", &["-s"]).as_deref() == Some("Darwin")
    {
        count = probe(runtime, "sysctl", &["-n", "hw.ncpu"]);
    }
    count
}

fn probe(runtime: &Runtime, name: &str, args: &[&str]) -> Option<String> {
    let program = runtime.find_on_path(name)?;
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(runtime.env())
        .current_dir(runtime.cwd())
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let output = crate::cleanup::run_session_output(
        command,
        None,
        crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
        crate::cleanup::LingerPolicy::Strict,
    )
    .ok()?;
    output.status.success().then(|| {
        let mut value = output.stdout.as_slice();
        while value.last() == Some(&b'\n') {
            value = &value[..value.len() - 1];
        }
        String::from_utf8_lossy(value).into_owned()
    })
}
fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
fn text(value: Option<&OsStr>) -> String {
    value.unwrap_or_default().to_string_lossy().into_owned()
}

fn source_home(
    runtime: &Runtime,
    home: &Path,
    base: &crate::repos_base::Base,
) -> Result<PathBuf, Failure> {
    let selected = runtime
        .value("DOT_TEST_SOURCE_HOME")
        .map(PathBuf::from)
        .map(|path| canonical(&path))
        .or_else(|| {
            toplevel(runtime).filter(|path| tree_ok(path) && matches_base(runtime, path, base))
        })
        .unwrap_or_else(|| home.to_path_buf());
    if selected != home {
        if !tree_ok(&selected) {
            return Err((
                2,
                format!("dot test: invalid source home: {}", selected.display()),
            ));
        }
        if !matches_base(runtime, &selected, base) {
            return Err((
                2,
                format!(
                    "dot test: source home does not match the configured base repository: {}",
                    selected.display()
                ),
            ));
        }
    }
    Ok(selected)
}

fn tree_ok(path: &Path) -> bool {
    path.join(TESTS).is_dir() && path.join(TESTS).join("helpers.sh").is_file()
}

/// Finds the checkout around the working directory whose own suites are not
/// among `suites`, which are the ones `tests` holds. An installed overlay's
/// suites are links into its checkout, so standing there reports nothing. Nor
/// does the source home, which is under test whatever suites run.
fn bypassed(
    runtime: &Runtime,
    homes: [&Path; 2],
    tests: &Path,
    suites: &[Suite],
) -> Option<Bypassed> {
    let checkout = toplevel(runtime).filter(|path| !homes.contains(&path.as_path()))?;
    // `home/` is the tree an overlay links into the configuration home; a base
    // repository is that home itself.
    let overlay = checkout.join("home").join(TESTS);
    let base = checkout.join(TESTS);
    let own = [&overlay, &base]
        .into_iter()
        .find(|dir| holds_suites(dir))?;
    let runs_own = suites
        .iter()
        .filter(|suite| suite.source != Source::Provider)
        .any(|suite| canonical(&suite.path).starts_with(canonical(own)));
    (!runs_own).then(|| Bypassed {
        running: tests.to_path_buf(),
        checkout: own.clone(),
        overlay: *own == overlay,
    })
}

fn holds_suites(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.filter_map(Result::ok).any(|entry| {
            let name = entry.file_name();
            !name.as_bytes().starts_with(b".") && name.as_bytes().ends_with(b"-test")
        })
    })
}

/// The root of the Git checkout around the working directory.
fn toplevel(runtime: &Runtime) -> Option<PathBuf> {
    git(
        runtime,
        &[OsString::from("-C"), runtime.cwd().as_os_str().to_owned()],
        &["rev-parse", "--show-toplevel"],
    )
    .map(OsString::from_vec)
    .map(PathBuf::from)
    .map(|path| canonical(&path))
}

fn matches_base(runtime: &Runtime, path: &Path, base: &crate::repos_base::Base) -> bool {
    let Some(prefix) = base.git_prefix() else {
        return false;
    };
    let Some(candidate) = git(
        runtime,
        &[OsString::from("-C"), path.as_os_str().to_owned()],
        &["rev-parse", "--git-common-dir"],
    ) else {
        return false;
    };
    let Some(client) = git(runtime, &prefix, &["rev-parse", "--git-common-dir"]) else {
        return false;
    };
    if canonical(&path.join(OsStr::from_bytes(&candidate)))
        != canonical(&runtime.home().join(OsStr::from_bytes(&client)))
    {
        return false;
    }
    git(runtime, &prefix, &["worktree", "list", "--porcelain"]).is_some_and(|list| {
        list.split(|byte| *byte == b'\n')
            .filter_map(|line| line.strip_prefix(b"worktree "))
            .any(|registered| canonical(Path::new(OsStr::from_bytes(registered))) == path)
    })
}

fn git(runtime: &Runtime, prefix: &[OsString], args: &[&str]) -> Option<Vec<u8>> {
    let program = runtime.git_program()?;
    let mut command = Command::new(program);
    command
        .args(prefix)
        .args(args)
        .env_clear()
        .envs(runtime.env())
        .current_dir(runtime.cwd())
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    crate::temp::sanitize_git_env(&mut command);
    let output = crate::cleanup::run_session_output(
        command,
        None,
        crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
        crate::cleanup::LingerPolicy::Strict,
    )
    .ok()?;
    output.status.success().then(|| {
        let mut bytes = output.stdout;
        while bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        bytes
    })
}

/// System temporary directory suites run under before the runner overrides it.
///
/// The per-suite `temporary` root nests deep enough to exceed the ~107-byte
/// Unix socket limit, so suites that mint sockets (tmux) build them below
/// this directory instead of below the overridden `TMPDIR`.
pub(crate) fn system_tmpdir(runtime: &Runtime) -> PathBuf {
    runtime
        .value("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// Caller variables that address the live interactive session: the tmux and
/// Herdr servers and panes, the VS Code window's CLI and Git IPC sockets, the WezTerm
/// GUI, the X11 or Wayland display (clipboard writes, real windows), and the
/// SSH agent (signing with the user's keys or prompting a hardware token).
/// Running `dot test` from a terminal must not let a suite that misses one of
/// these act on that session. Suites that exercise them set their own fakes.
///
/// This removes the environment's pointers, not every route to the session:
/// libwayland still tries `$XDG_RUNTIME_DIR/wayland-0`, `wezterm cli` finds
/// the GUI socket itself, xdg-open in a detected desktop hands off to `gio`
/// or `kde-open`, and macOS `open` and `pbcopy` need no variable.
/// `tests/test_command.rs` and `docs/extensions.md` mirror this list; update
/// them together.
const LIVE_SESSION_VARIABLES: [&str; 16] = [
    "TMUX",
    "TMUX_PANE",
    "HERDR_BIN_PATH",
    "HERDR_CONFIG_PATH",
    "HERDR_ENV",
    "HERDR_PANE_ID",
    "HERDR_SESSION",
    "HERDR_TAB_ID",
    "HERDR_WORKSPACE_ID",
    "VSCODE_IPC_HOOK_CLI",
    "VSCODE_GIT_IPC_HANDLE",
    "WEZTERM_UNIX_SOCKET",
    "WEZTERM_PANE",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "SSH_AUTH_SOCK",
];

/// Live-session channels with a default that unsetting would fall back to,
/// so each gets a value that fails closed instead.
///
/// - `TMUX_TMPDIR`: without `TMUX`, a bare `tmux` (or `tmux -L`) resolves its
///   socket under `/tmp/tmux-UID`, where the user's own server lives, and
///   tmux also falls back to `/tmp` when `TMUX_TMPDIR` does not exist.
///   `/dev/null` exists on every supported platform but cannot hold the
///   `tmux-UID` directory, so every such client fails before connecting.
///   Tests that need a server pass `-S` with a socket under
///   `DOT_TEST_SYSTEM_TMPDIR`, or set their own `TMUX_TMPDIR`.
/// - `HERDR_SOCKET_PATH` and `HERDR_CLIENT_SOCKET_PATH`: removing these would
///   let Herdr use its default sockets under the user's config directory.
///   The client derives its socket from the API path or uses the legacy
///   client-only override. Neither can connect or bind below `/dev/null`.
/// - `BROWSER`: generic-mode `xdg-open`, `sensible-browser`, and `gh`
///   (absent `GH_BROWSER` or its own `browser` setting) fall back to the
///   desktop's opener when it is unset; `false` makes them fail instead.
///   Python's `webbrowser` still tries its other registered browsers.
/// - `DBUS_SESSION_BUS_ADDRESS`: GLib and sd-bus fall back to
///   `$XDG_RUNTIME_DIR/bus`, the live session bus behind desktop
///   notifications and Secret Service credential lookups; client libraries
///   reject the unknown `disabled:` transport.
const LIVE_SESSION_OVERRIDES: [(&str, &str); 5] = [
    ("TMUX_TMPDIR", "/dev/null"),
    ("HERDR_SOCKET_PATH", "/dev/null/herdr.sock"),
    ("HERDR_CLIENT_SOCKET_PATH", "/dev/null/herdr-client.sock"),
    ("BROWSER", "false"),
    ("DBUS_SESSION_BUS_ADDRESS", "disabled:"),
];

/// The directory of the Git that macOS's `/usr/bin/git` starts, or `None` for
/// any other Git.
///
/// That path is a shim. It looks up the active developer tools on every call,
/// which takes longer than most Git commands of a test: 21 to 24 ms per call on
/// a hosted runner, against 7 to 9 ms for the Git behind it. Suites start Git
/// thousands of times. The Git behind it cannot find its subcommands through a
/// link, so callers put this directory on `PATH` instead of linking to it.
fn behind_git_shim(git: &Path) -> Option<PathBuf> {
    // Every suite asks, and the answer cannot change during a run.
    static BEHIND: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    if !cfg!(target_os = "macos") || git != Path::new("/usr/bin/git") {
        return None;
    }
    BEHIND
        .get_or_init(|| {
            let mut command = Command::new(git);
            command
                .arg("--exec-path")
                .env_remove("GIT_EXEC_PATH")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let output = crate::cleanup::run_session_output(
                command,
                None,
                crate::cleanup::COMMAND_CAPTURE_LIMIT_BYTES,
                crate::cleanup::LingerPolicy::Detach,
            )
            .ok()?;
            let line = output.stdout.strip_suffix(b"\n")?;
            let directory = PathBuf::from(OsStr::from_bytes(line));
            (output.status.success()
                && directory.is_absolute()
                && executable(&directory.join("git")))
            .then_some(directory)
        })
        .clone()
}

/// Prepare the deterministic host Git backend and each suite's environment.
pub(crate) fn environment(
    context: &Context<'_>,
    options: &Options,
    suite: &Suite,
    root: &Path,
    temporary: &Path,
    result: &Path,
) -> Result<BTreeMap<OsString, OsString>, Failure> {
    let runtime = context.runtime;
    let host = &context.home;
    let source = &context.source_home;
    let backend = root.join("system-git");
    let mut candidates: Vec<PathBuf> = runtime
        .value("DOT_TEST_SYSTEM_GIT")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    candidates.extend(["/usr/bin/git", "/bin/git", "/opt/homebrew/bin/git"].map(PathBuf::from));
    if let Some(prefix) = runtime.value("PREFIX") {
        candidates.push(Path::new(prefix).join("bin/git"));
    }
    let system_git = candidates
        .into_iter()
        .find(|path| {
            path.is_absolute()
                && executable(path)
                && [source, host].iter().all(|home| {
                    let rejected = home.join(".local/bin/git");
                    match (fs::metadata(path), fs::metadata(rejected)) {
                        (Ok(a), Ok(b)) => (a.dev(), a.ino()) != (b.dev(), b.ino()),
                        _ => true,
                    }
                })
        })
        .ok_or_else(|| (2, "dot test: could not find a system Git executable".into()))?;
    let behind_shim = behind_git_shim(&system_git);
    if behind_shim.is_none() && !backend.exists() {
        fs::create_dir(&backend)
            .and_then(|()| std::os::unix::fs::symlink(&system_git, backend.join("git")))
            .map_err(|_| {
                (
                    2,
                    "dot test: could not configure system Git executable".into(),
                )
            })?;
    }
    let mut path = runtime.value("PATH").unwrap_or_default().to_os_string();
    let source_bin = source.join(".local/bin");
    let mut paths: Vec<_> = std::env::split_paths(&path).collect();
    if paths.first() == Some(&source_bin) {
        paths.remove(0);
    }
    paths.insert(0, behind_shim.unwrap_or(backend));
    paths.insert(0, source_bin);
    let provider = suite.source == Source::Provider && source != host;
    if source != host {
        paths.push(host.join(".local/bin"));
    }
    if provider {
        paths.remove(0);
    }
    path = std::env::join_paths(paths).map_err(|_| (2, "dot test: invalid PATH".into()))?;
    let child_home = if provider { host } else { source };
    // The per-suite XDG roots named below must exist: tools that require
    // a runtime directory fail on a missing one where an unset variable
    // would have fallen back cleanly.
    for name in [
        "xdg-cache",
        "xdg-state",
        "xdg-config",
        "xdg-data",
        "xdg-runtime",
    ] {
        match fs::create_dir(temporary.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => {
                return Err((
                    2,
                    "dot test: could not configure per-suite XDG roots".into(),
                ));
            }
        }
    }
    let mut env = runtime.env().clone();
    // Suite interpreters start before their helpers can isolate fixtures. Keep
    // caller startup files from rewriting the runner's PATH or touching HOME;
    // suites may still opt in explicitly when testing child shell startup.
    env.remove(OsStr::new("BASH_ENV"));
    env.remove(OsStr::new("ENV"));
    env.remove(OsStr::new("DOT_CLIENT_GIT_DIR"));
    env.remove(OsStr::new("DOT_TEST_TIMEOUT_EXPIRED_FILE"));
    // The update lock claim and its handoff markers belong to the run
    // that minted them. A suite inheriting the token could present it
    // to a nested `dot` as if it held the account lock itself.
    for key in crate::update_engine::CONTINUATION_ENV {
        env.remove(OsStr::new(key));
    }
    for key in LIVE_SESSION_VARIABLES {
        env.remove(OsStr::new(key));
    }
    // Herdr's terminal identity is also used for mux routing. Preserve
    // other terminal identities for suites that test their capabilities.
    if env.get(OsStr::new("TERM_PROGRAM")).map(OsString::as_os_str) == Some(OsStr::new("herdr")) {
        env.remove(OsStr::new("TERM_PROGRAM"));
        env.remove(OsStr::new("TERM_PROGRAM_VERSION"));
    }
    for (key, value) in LIVE_SESSION_OVERRIDES {
        env.insert(key.into(), value.into());
    }
    for (key, value) in [
        ("HOME", child_home.as_os_str().to_owned()),
        ("PATH", path),
        ("TMPDIR", temporary.as_os_str().to_owned()),
        (
            "DOT_TEST_SYSTEM_TMPDIR",
            system_tmpdir(runtime).into_os_string(),
        ),
        (
            "XDG_CACHE_HOME",
            temporary.join("xdg-cache").into_os_string(),
        ),
        (
            "XDG_STATE_HOME",
            temporary.join("xdg-state").into_os_string(),
        ),
        // Every XDG root is per-suite, not just cache and state: suites
        // run in parallel against the real HOME, so an inherited or
        // HOME-derived config/data/runtime root is shared mutable state
        // between suites and with the account's live tools. A suite
        // that needs the installed configuration reads it through HOME
        // or DOT_TEST_SOURCE_HOME explicitly.
        (
            "XDG_CONFIG_HOME",
            temporary.join("xdg-config").into_os_string(),
        ),
        ("XDG_DATA_HOME", temporary.join("xdg-data").into_os_string()),
        (
            "XDG_RUNTIME_DIR",
            temporary.join("xdg-runtime").into_os_string(),
        ),
        ("DOT_TEST", "1".into()),
        (
            "DOT_TEST_STYLE",
            if options.child_style { "1" } else { "0" }.into(),
        ),
        ("DOT_TEST_JOBS", options.jobs.to_string().into()),
        (
            "DOT_TEST_PARALLEL",
            if options.parallel { "1" } else { "0" }.into(),
        ),
        (
            "DOT_TEST_DOT_ROOT",
            runtime.source_root().as_os_str().to_owned(),
        ),
        ("DOT_TEST_HOST_HOME", host.as_os_str().to_owned()),
        ("DOT_TEST_SOURCE_HOME", child_home.as_os_str().to_owned()),
        ("DOT_TEST_RESULT_FILE", result.as_os_str().to_owned()),
        ("DOT_TEST_SYSTEM_GIT", system_git.into_os_string()),
        (
            "DOT_TEST_REPORTER",
            runtime
                .source_root()
                .join("lib/dot/public/test-reporter-v1")
                .into_os_string(),
        ),
        (
            "DOT_RUN_BOUNDED",
            runtime
                .source_root()
                .join("lib/dot/public/run-bounded-v1")
                .into_os_string(),
        ),
        (
            "DOT_TEST_TIMEOUT",
            runtime
                .source_root()
                .join("lib/dot/public/test-timeout-v1")
                .into_os_string(),
        ),
    ] {
        env.insert(key.into(), value);
    }
    // Mise shims on PATH resolve installed tools through mise's own
    // roots, which default under the XDG roots isolated above. Pin
    // them to the host account's mise directories — in every run, not
    // only from a worktree — or every shimmed tool reads as not
    // installed. A caller's explicit MISE_* root still wins.
    for (key, suffix) in [
        ("MISE_DATA_DIR", ".local/share/mise"),
        ("MISE_CONFIG_DIR", ".config/mise"),
        ("MISE_STATE_DIR", ".local/state/mise"),
        ("MISE_CACHE_DIR", ".cache/mise"),
    ] {
        env.entry(key.into())
            .or_insert_with(|| host.join(suffix).into_os_string());
    }
    if suite.source == Source::Provider {
        env.insert(
            "DOT_TEST_REQUESTED_JOBS".into(),
            options.requested_jobs.clone(),
        );
    }
    Ok(env)
}

pub(crate) fn label(suite: &Suite) -> String {
    suite_label(&suite.name)
}

#[cfg(test)]
mod tests {
    use super::{Source, Suite, TESTS, bypassed, child_style, system_tmpdir};
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::PathBuf;

    #[test]
    fn terminal_enables_child_style_without_gum() {
        assert!(child_style(true, false, true));
        assert!(child_style(true, true, false));
        assert!(!child_style(false, true, true));
        assert!(!child_style(true, false, false));
    }

    fn runtime_with(env: BTreeMap<OsString, OsString>) -> crate::app::Runtime {
        let cwd = std::env::temp_dir();
        crate::app::Runtime::from_env(&env, &cwd).expect("runtime")
    }

    /// An installed overlay's suites are links into its checkout. Standing
    /// there is no trap; standing in another checkout of it is one.
    #[test]
    fn only_a_checkout_whose_suites_do_not_run_is_bypassed() {
        let dir = dot_test_support::TempDir::new("bypassed").expect("scratch");
        let root = dir.path().canonicalize().expect("scratch root");
        let home = root.join("home");
        let tests = home.join(TESTS);
        std::fs::create_dir_all(&tests).expect("tests");
        let [installed, worktree] = ["installed", "worktree"].map(|name| {
            let checkout = root.join(name);
            let own = checkout.join("home").join(TESTS);
            std::fs::create_dir_all(&own).expect("own tests");
            std::fs::write(own.join("overlay-test"), "").expect("own suite");
            let status = dot_test_support::git()
                .args(["init", "-q"])
                .arg(&checkout)
                .status()
                .expect("git");
            assert!(status.success());
            checkout
        });
        let link = tests.join("overlay-test");
        std::os::unix::fs::symlink(
            installed.join("home").join(TESTS).join("overlay-test"),
            &link,
        )
        .expect("installed link");
        let suites = [Suite {
            name: "overlay".into(),
            path: link,
            source: Source::Extension,
            early: false,
            discovery: super::Discovery::Ready,
        }];
        let env: BTreeMap<OsString, OsString> = std::env::vars_os()
            .filter(|(key, _)| key == "PATH")
            .chain([("HOME".into(), home.clone().into())])
            .collect();
        let found_from = |cwd: &std::path::Path, source: &std::path::Path| {
            let runtime = crate::app::Runtime::from_env(&env, cwd).expect("runtime");
            bypassed(&runtime, [&home, source], &tests, &suites)
                .map(|found| (found.running, found.checkout, found.overlay))
        };
        let found = |cwd: &std::path::Path| found_from(cwd, &home);
        assert_eq!(found(&installed), None);
        assert_eq!(found(&home), None);
        let own = worktree.join("home").join(TESTS);
        assert_eq!(found(&worktree), Some((tests.clone(), own.clone(), true)));
        assert_eq!(found(&own), Some((tests.clone(), own, true)));
        // A separate clone of the base repository holds them at its top.
        std::fs::rename(worktree.join("home/.local"), worktree.join(".local")).expect("base");
        let base = worktree.join(TESTS);
        assert_eq!(found(&worktree), Some((tests.clone(), base, false)));
        // A linked worktree of it is the source home.
        assert_eq!(found_from(&worktree, &worktree), None);
    }

    #[test]
    fn system_tmpdir_prefers_runtime_tmpdir() {
        let env = BTreeMap::from([("TMPDIR".into(), OsString::from("/var/folders/x/T"))]);
        assert_eq!(
            system_tmpdir(&runtime_with(env)),
            PathBuf::from("/var/folders/x/T")
        );
    }

    #[test]
    fn system_tmpdir_defaults_to_tmp() {
        assert_eq!(
            system_tmpdir(&runtime_with(BTreeMap::new())),
            PathBuf::from("/tmp")
        );
    }

    #[test]
    fn system_tmpdir_treats_empty_tmpdir_as_unset() {
        let env = BTreeMap::from([("TMPDIR".into(), OsString::new())]);
        assert_eq!(system_tmpdir(&runtime_with(env)), PathBuf::from("/tmp"));
    }
}
