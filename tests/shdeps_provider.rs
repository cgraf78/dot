//! End-to-end native contracts for the Shdeps provider coordinator.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::fs::File;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::{Read as _, Write as _};
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
use std::os::fd::AsRawFd as _;
// FromRawFd transfers only happen on the PTY-capable platforms; Android's
// pidfd path brings its own scoped import.
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::FromRawFd as _;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::fs::OpenOptionsExt as _;

use dot_test_support::TempDir;

fn write_exec(path: &Path, body: &[u8]) {
    dot_test_support::install_fixture_executable(path, body, 0o755)
        .expect("install executable fixture");
}

fn git(dir: &Path, args: &[&str]) {
    let output = dot_test_support::git()
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run fixture git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_head(dir: &Path) -> Vec<u8> {
    let output = dot_test_support::git()
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("read fixture revision");
    assert!(
        output.status.success(),
        "git rev-parse: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// Locate a real host command for the deliberately closed fixture PATH.
/// The real Python interpreter fixtures run helpers with, never a PATH
/// `python3` that may be a launcher forking the interpreter and waiting.
fn fixture_python() -> PathBuf {
    if Path::new("/usr/bin/python3").is_file() {
        PathBuf::from("/usr/bin/python3")
    } else {
        fixture_command("python3").expect("fixture Python")
    }
}

fn fixture_command(name: &str) -> Option<PathBuf> {
    let local_bin = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/bin"));
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let command = directory.join(name);
        if local_bin
            .as_ref()
            .is_some_and(|directory| command == directory.join(name))
        {
            continue;
        }
        let Ok(metadata) = command.metadata() else {
            continue;
        };
        if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
            return Some(command);
        }
    }
    None
}

struct Fixture {
    _scratch: TempDir,
    root: PathBuf,
    binary: PathBuf,
    home: PathBuf,
    state: PathBuf,
    provider: PathBuf,
}

/// How the fixture's Dot is installed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// A development checkout: a Git repository owning a Cargo-built binary.
    Checkout,
    /// A packaged release root, the shape Shdeps maintains for a
    /// `github:release` dependency: the binary beside `.dot-install.json`,
    /// no `.git` of its own.
    Release,
}

/// The commit the fixture's initial release metadata names. It differs from
/// the test binary's compiled commit, the way an installed release differs
/// from the one the Tools stage is about to install.
const OLD_RELEASE_COMMIT: &str = "1111111111111111111111111111111111111111";

/// Copy the directory tree at `from` into `to` (files and directories only).
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("tree directory");
    for entry in std::fs::read_dir(from).expect("read tree") {
        let entry = entry.expect("tree entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("tree entry type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy tree file");
        }
    }
}

/// Write packaged-release install metadata naming `commit` into `root`.
fn write_release_metadata(root: &Path, commit: &str) {
    std::fs::write(
        root.join(".dot-install.json"),
        format!(
            "{{\n  \"schema\": 1,\n  \"method\": \"release\",\n  \"commit\": \"{commit}\",\n  \"repo\": \"cgraf78/dot\"\n}}\n"
        ),
    )
    .expect("release metadata");
}

impl Fixture {
    fn new(tag: &str) -> Self {
        Self::with_layout(tag, Layout::Checkout)
    }

    /// A fixture whose Dot is a packaged release root.
    fn release(tag: &str) -> Self {
        Self::with_layout(tag, Layout::Release)
    }

    fn with_layout(tag: &str, layout: Layout) -> Self {
        let scratch = TempDir::new_exec(tag).expect("scratch");
        let root = scratch.path().join("dot-source");
        let home = scratch.path().join("home");
        let state = scratch.path().join("state");
        let provider = scratch.path().join("provider");
        std::fs::create_dir_all(root.join("support")).expect("support");
        let binary = match layout {
            Layout::Checkout => {
                dot_test_support::owned_dot_binary(&root, Path::new(env!("CARGO_BIN_EXE_dot")))
                    .expect("fixture-owned binary")
            }
            Layout::Release => {
                std::fs::create_dir_all(root.join("lib/dot/public")).expect("public API");
                write_release_metadata(&root, OLD_RELEASE_COMMIT);
                let binary = root.join("dot");
                dot_test_support::copy_dot_binary(Path::new(env!("CARGO_BIN_EXE_dot")), &binary)
                    .expect("release binary");
                binary
            }
        };
        std::fs::create_dir_all(home.join(".config/dot")).expect("config");
        std::fs::create_dir_all(&state).expect("state");
        std::fs::create_dir_all(&provider).expect("provider");
        let installer = provider.join("install.sh");
        // Modes that idle until Dot's teardown ends them (and the prompt
        // helper's after-signal mode) give up on their own after at least
        // 300s: far past these tests' deadlines of at most 30s per wait, so
        // teardown is still what ends them, yet a failed run cannot leave
        // one running forever.
        write_exec(
            &installer,
            br#"#!/usr/bin/env bash
if [[ ${1:-} == --bootstrap ]]; then
  [[ -z ${DOT_TEST_PROVIDER_BOOTSTRAP_DIAGNOSTIC:-} ]] || printf '%s\n' 'bootstrap diagnostic' >&2
  if [[ ${DOT_TEST_PROVIDER_BOOTSTRAP_OVERFLOW:-0} == 1 ]]; then
    printf -v flood '%8192s' ''
    flood=${flood// /x}
    for ((chunk = 0; chunk < 512; chunk++)); do
      printf '%s' "$flood" >&2
    done
  fi
  if [[ -n ${DOT_TEST_PROVIDER_BOOTSTRAP_RECORD:-} ]]; then
    printf '%s %s\n' "${SHDEPS_FORCE:-0}" "${SHDEPS_BOOTSTRAP_FORCE:-0}" >>"$DOT_TEST_PROVIDER_BOOTSTRAP_RECORD"
  fi
  [[ ${DOT_TEST_PROVIDER_BOOTSTRAP_FAIL:-0} != 1 ]] || return "${DOT_TEST_PROVIDER_BOOTSTRAP_FAIL_CODE:-7}"
  if [[ ${DOT_TEST_PROVIDER_BOOTSTRAP_FAIL_UNFORCED:-0} == 1 && ${SHDEPS_BOOTSTRAP_FORCE:-0} != 1 ]]; then return 7; fi
  if [[ ${SHDEPS_BOOTSTRAP_FORCE:-0} == 1 && -n ${DOT_TEST_PROVIDER_REFRESHED:-} ]]; then
    : >"$DOT_TEST_PROVIDER_REFRESHED"
  fi
  if [[ ${DOT_TEST_PROVIDER_SIGNAL_BOOTSTRAP:-0} == 1 ]]; then
    printf '%s\n' "$BASHPID" >"$DOT_TEST_PROVIDER_SIGNAL_LEADER_PID"
    "$DOT_TEST_PROVIDER_SIGNAL_HELPER" "$PPID" \
      "$DOT_TEST_PROVIDER_SIGNAL_PID" "$DOT_TEST_PROVIDER_SIGNAL_RECORD"
    return $?
  fi
  if [[ ${DOT_TEST_PROVIDER_BOOTSTRAP_ESCAPE_STDERR:-0} == 1 ]]; then
    "$DOT_TEST_PROVIDER_PYTHON" "$DOT_TEST_PROVIDER_ESCAPE_HELPER" >/dev/null &
    ready_deadline=$((SECONDS + 10))
    until [[ -s $DOT_TEST_PROVIDER_ESCAPE_PID ]]; do
      ((SECONDS < ready_deadline)) || return 27
      sleep 0.01
    done
  fi
  source_dir=${BASH_SOURCE[0]%/*}
  if [[ $source_dir != "$SHDEPS_DIR" ]]; then
    mkdir -p "$SHDEPS_DIR"
    cp "$DOT_TEST_PROVIDER_DIR/shdeps" "$SHDEPS_DIR/shdeps"
    cp "$DOT_TEST_PROVIDER_DIR/shdeps.sh" "$SHDEPS_DIR/shdeps.sh"
    cp "$DOT_TEST_PROVIDER_DIR/install.sh" "$SHDEPS_DIR/install.sh"
  fi
  _SHDEPSW_BIN=${DOT_TEST_BOOTSTRAP_BIN:-$SHDEPS_DIR/shdeps}
  shdeps_update() {
    PATH="$SHDEPS_BIN_DIR:$PATH" SHDEPS_DIR="$DOT_TEST_PROVIDER_DIR" "$_SHDEPSW_BIN" update
  }
fi
"#,
        );
        std::fs::write(provider.join("shdeps.sh"), b"# fixture wrapper\n")
            .expect("provider wrapper");
        write_exec(
            &provider.join("shdeps"),
            br#"#!/usr/bin/env bash
case ${1:-} in
  __api)
    case ${2:-} in
      version)
        if [[ ${DOT_TEST_PROVIDER_SIGNAL_ABI:-0} == 1 ]]; then
          exec "$DOT_TEST_PROVIDER_SIGNAL_HELPER" "$PPID" \
            "$DOT_TEST_PROVIDER_SIGNAL_PID" "$DOT_TEST_PROVIDER_SIGNAL_RECORD"
        fi
        if [[ ${DOT_TEST_PROVIDER_ABI_LEAK_STDOUT:-0} == 1 ]]; then
          (sleep 30) &
          printf '%s\n' "$!" >"$DOT_TEST_PROVIDER_ABI_DESCENDANT_PID"
        fi
        if [[ ${DOT_TEST_PROVIDER_ABI_SLEEP:-0} == 1 ]]; then
          sleep "${DOT_TEST_PROVIDER_ABI_SLEEP_SECONDS:-5}"
        fi
        if [[ ${DOT_TEST_PROVIDER_ABI_OVERFLOW:-0} == 1 ]]; then
          printf -v flood '%8192s' ''
          flood=${flood// /x}
          for ((chunk = 0; chunk < 512; chunk++)); do
            printf '%s' "$flood"
          done
        fi
        printf 'abi:1\n'
        ;;
      capability)
        case ${3:-} in
          owned-subprocess-cancellation-v1|prompt-fifo-reader-before-event-v1) ;;
          *) exit 2 ;;
        esac
        [[ -z ${DOT_TEST_PROVIDER_CAPABILITY_RECORD:-} ]] ||
          printf '%s\n' "$3" >>"$DOT_TEST_PROVIDER_CAPABILITY_RECORD"
        if [[ ${DOT_TEST_PROVIDER_CAPABILITY_SLEEP:-0} == 1 ]]; then
          sleep "${DOT_TEST_PROVIDER_CAPABILITY_SLEEP_SECONDS:-5}"
        fi
        if [[ ${DOT_TEST_PROVIDER_CAPABILITY_OVERFLOW:-0} == 1 ]]; then
          printf -v flood '%8192s' ''
          flood=${flood// /x}
          for ((chunk = 0; chunk < 512; chunk++)); do
            printf '%s' "$flood"
          done
        fi
        if [[ ${DOT_TEST_PROVIDER_REQUIRE_REFRESH:-0} == 1 ]]; then
          [[ -e $DOT_TEST_PROVIDER_REFRESHED ]] || exit 1
        fi
        if [[ ${3:-} == prompt-fifo-reader-before-event-v1 && -n ${DOT_TEST_PROVIDER_SWAP_AFTER_CAPABILITY:-} ]]; then
          mv "$DOT_TEST_PROVIDER_SWAP_AFTER_CAPABILITY" "$DOT_TEST_PROVIDER_DIR/shdeps"
        fi
        if [[ ${3:-} == owned-subprocess-cancellation-v1 ]]; then
          [[ ${DOT_TEST_PROVIDER_REJECT_CAPABILITY:-0} != 1 ]]
        else
          [[ ${DOT_TEST_PROVIDER_REJECT_PROMPT_CAPABILITY:-0} != 1 ]]
        fi
        ;;
      *) exit 2 ;;
    esac
    ;;
  update)
    if [[ -n ${DOT_TEST_PROVIDER_POST_EXIT_STREAM:-} ]]; then
      exec "$DOT_TEST_PROVIDER_PYTHON" "$DOT_TEST_PROVIDER_POST_EXIT_HELPER"
    fi
    if [[ -n ${DOT_TEST_PROVIDER_EXIT_CODE:-} ]]; then
      exit "$DOT_TEST_PROVIDER_EXIT_CODE"
    fi
    if [[ ${DOT_TEST_PROVIDER_FOREGROUND_INTERRUPT:-0} == 1 ]]; then
      "$DOT_TEST_PROVIDER_FOREGROUND_HELPER" \
        --exact provider_foreground_interrupt_helper --nocapture &
      foreground=$!
      trap 'kill -KILL -- "-$foreground" 2>/dev/null || true; wait "$foreground" 2>/dev/null || true' EXIT
      wait "$foreground"
      status=$?
      trap - EXIT
      exit "$status"
    fi
    if [[ -n ${DOT_TEST_PROVIDER_FINAL_PROMPT_EXIT_CODE:-} ]]; then
      [[ -p ${SHDEPS_PROGRESS_PROMPT_ACK:-} ]] || exit 21
      exec "$DOT_TEST_PROVIDER_PYTHON" "$DOT_TEST_PROVIDER_PROMPT_HELPER" final \
        "$SHDEPS_PROGRESS_PROMPT_ACK" \
        "$DOT_TEST_PROVIDER_PROMPT_PATH.reader-ready" \
        "$DOT_TEST_PROVIDER_PROMPT_PATH" \
        "$DOT_TEST_PROVIDER_PROMPT_RELEASE" \
        "${DOT_TEST_PROVIDER_FINAL_PID:-/dev/null}" \
        "$DOT_TEST_PROVIDER_FINAL_PROMPT_EXIT_CODE" \
        "${DOT_TEST_PROVIDER_FINAL_PROMPT_NEWLINE:-0}"
    fi
    if [[ ${DOT_TEST_PROVIDER_PARENT_TOPOLOGY:-0} == 1 ]]; then
      printf '%s\n' "$BASHPID" >"$DOT_TEST_PROVIDER_TOPOLOGY_PID"
      ready_deadline=$((SECONDS + 10))
      until [[ -e $DOT_TEST_PROVIDER_TOPOLOGY_RELEASE ]]; do
        ((SECONDS < ready_deadline)) || exit 29
        sleep 0.01
      done
    fi
    if [[ ${DOT_TEST_PROVIDER_HANG:-0} == 1 ]]; then
      trap 'printf "%s\n" HUP >>"$DOT_TEST_PROVIDER_SIGNAL_RECORD"' HUP
      trap 'printf "%s\n" INT >>"$DOT_TEST_PROVIDER_SIGNAL_RECORD"' INT
      trap 'printf "%s\n" QUIT >>"$DOT_TEST_PROVIDER_SIGNAL_RECORD"' QUIT
      set -m
      (
        trap '' HUP INT QUIT TERM
        printf '%s\n' "$BASHPID" >"$DOT_TEST_PROVIDER_HANG_DESCENDANT_PID"
        for ((round = 0; round < 300; round++)); do sleep 1; done
      ) </dev/null >/dev/null 2>&1 &
      descendant=$!
      trap 'printf "%s\n" TERM >>"$DOT_TEST_PROVIDER_SIGNAL_RECORD"; kill -KILL -- "-$descendant" 2>/dev/null || true; wait "$descendant" 2>/dev/null || true; exit 143' TERM
      printf '%s\n' "$BASHPID" >"$DOT_TEST_PROVIDER_HANG_PID"
      # `wait` returns only for a trapped signal or once the descendant has
      # gone; the cap just stops an instant-return spin after that.
      for ((round = 0; round < 1000; round++)); do wait || true; done
    fi
    if [[ ${DOT_TEST_PROVIDER_LIVE_OUTPUT:-0} == 1 ]]; then
      trap '' TERM
      printf '%s\n' \
        '{"event":"warning","status":"warning","detail":"provider live stdout"}'
      printf '%s\n' 'provider live stderr' >&2
      printf '%s\n' "$BASHPID" >"$DOT_TEST_PROVIDER_LIVE_PID"
      # An orphaned sleep holds the lifetime lease until it exits; keep the
      # idle granularity an order of magnitude under the lease-proof deadline.
      for ((round = 0; round < 3000; round++)); do sleep 0.1; done
    fi
    if [[ -n ${DOT_TEST_PROVIDER_OVERFLOW_STREAM:-} ]]; then
      trap ': >"$DOT_TEST_PROVIDER_OVERFLOW_STOPPED"; exit 143' TERM
      printf '%s\n' "$BASHPID" >"$DOT_TEST_PROVIDER_OVERFLOW_PID"
      printf -v flood '%8192s' ''
      flood=${flood// /x}
      for ((chunk = 0; chunk < 512; chunk++)); do
        if [[ $DOT_TEST_PROVIDER_OVERFLOW_STREAM == stdout ]]; then
          printf '%s' "$flood"
        else
          printf '%s' "$flood" >&2
        fi
      done
      # Bash defers a TERM trap across a foreground sleep while
      # teardown grace is one second; keep the idle granularity an
      # order of magnitude under it so the trap always wins.
      for ((round = 0; round < 3000; round++)); do sleep 0.1; done
    fi
    if [[ ${DOT_TEST_PROVIDER_MANY_EVENTS:-0} == 1 ]]; then
      trap ': >"$DOT_TEST_PROVIDER_MANY_EVENTS_STOPPED"; exit 143' TERM
      printf '%s\n' "$BASHPID" >"$DOT_TEST_PROVIDER_MANY_EVENTS_PID"
      for ((event = 0; event < 5000; event++)); do
        printf '%s\n' \
          '{"event":"item","group":"cargo","status":"changed","name":"small","detail":"event"}'
      done
      printf '%s\n' \
        '{"event":"summary","status":"changed","changed":1,"warnings":0,"current":0,"skipped":0,"failed":0}'
      # Bash defers a TERM trap across a foreground sleep while
      # teardown grace is one second; keep the idle granularity an
      # order of magnitude under it so the trap always wins.
      for ((round = 0; round < 3000; round++)); do sleep 0.1; done
    fi
    if [[ ${DOT_TEST_PROVIDER_BACKPRESSURE:-0} == 1 ]]; then
      trap 'printf "%s\n" INT >"$DOT_TEST_PROVIDER_BACKPRESSURE_SIGNAL"; exit 130' INT
      trap 'printf "%s\n" TERM >"$DOT_TEST_PROVIDER_BACKPRESSURE_SIGNAL"; exit 143' TERM
      printf '%s\n' "$BASHPID" >"$DOT_TEST_PROVIDER_BACKPRESSURE_PID"
      printf -v flood '%8192s' ''
      flood=${flood// /x}
      printf '%s' '{"event":"warning","status":"warning","detail":"PROVIDER-BLOCKED '
      # Stay below Dot's per-frame safety limit while exceeding ordinary pipe
      # capacity, so this exercises a blocked outward sink rather than the
      # oversized-provider-frame rejection path.
      for ((chunk = 0; chunk < 64; chunk++)); do
        printf '%s' "$flood"
      done
      printf '%s\n' '"}'
      # Bash defers a TERM trap across a foreground sleep while teardown
      # grace is one second; keep the idle granularity an order of
      # magnitude under it so the trap always wins.
      for ((round = 0; round < 3000; round++)); do sleep 0.1; done
    fi
    if [[ ${DOT_TEST_PROVIDER_BACKPRESSURE_EXIT130:-0} == 1 ]]; then
      printf '%s\n' "$BASHPID" >"$DOT_TEST_PROVIDER_BACKPRESSURE_PID"
      printf -v flood '%8192s' ''
      flood=${flood// /x}
      printf '%s' '{"event":"warning","status":"warning","detail":"PROVIDER-EXIT130 '
      for ((chunk = 0; chunk < 64; chunk++)); do
        printf '%s' "$flood"
      done
      printf '%s\n' '"}'
      # Trail the frame with unterminated padding larger than the capture
      # socket's buffer. Otherwise the whole frame can still be buffered
      # when Dot observes the exit, so it is never rendered and the unread
      # CLI pipe never blocks. Padding forces Dot to consume the newline
      # (and queue the ~512KB render) while the provider is still alive;
      # it stays under the 1MB run budget and is never interpreted.
      for ((chunk = 0; chunk < 48; chunk++)); do
        printf '%s' "$flood"
      done
      exit 130
    fi
    if [[ ${DOT_TEST_PROVIDER_SIGNAL_DURING_TEARDOWN:-0} == 1 ]]; then
      dot_pid=$PPID
      set -m
      # After latching Dot's SIGINT the descendant must not fork again: the
      # provider's TERM handler group-KILLs it at that very moment, and Darwin
      # (unlike Linux) does not make killpg atomic against an in-flight fork.
      # A `sleep` loop there can leak one lease-holding child past the group
      # kill, which Dot then rightly reports as 125. `exec` keeps the same PID
      # and the ignored TERM without creating another process.
      (
        trap 'kill -STOP "$dot_pid"; printf "%s\n" TERM >"$DOT_TEST_PROVIDER_TEARDOWN_SIGNAL"; kill -INT "$dot_pid"; kill -CONT "$dot_pid"; trap "" TERM; exec sleep 30' TERM
        printf '%s\n' "$BASHPID" >"$DOT_TEST_PROVIDER_TEARDOWN_PID"
        for ((round = 0; round < 300; round++)); do sleep 1; done
      ) </dev/null >/dev/null 2>&1 &
      teardown_descendant=$!
      trap 'kill -KILL -- "-$teardown_descendant" 2>/dev/null || true; wait "$teardown_descendant" 2>/dev/null || true; exit 143' TERM
      ready_deadline=$((SECONDS + 10))
      until [[ -s $DOT_TEST_PROVIDER_TEARDOWN_PID ]]; do
        ((SECONDS < ready_deadline)) || exit 26
        sleep 0.01
      done
    fi
    if [[ ${DOT_TEST_PROVIDER_LEAK_STDOUT:-0} == 1 ]]; then
      set -m
      (trap '' HUP INT QUIT TERM; sleep 30) </dev/null &
      descendant=$!
      trap 'kill -KILL -- "-$descendant" 2>/dev/null || true; wait "$descendant" 2>/dev/null || true' EXIT
      printf '%s\n' "$descendant" >"$DOT_TEST_PROVIDER_DESCENDANT_PID"
      exit 0
    fi
    if [[ ${DOT_TEST_PROVIDER_ESCAPE_OUTPUT:-0} == 1 ]]; then
      case ${DOT_TEST_PROVIDER_ESCAPE_STREAM:-} in
        stdout)
          "$DOT_TEST_PROVIDER_PYTHON" "$DOT_TEST_PROVIDER_ESCAPE_HELPER" \
            --exact provider_exit_does_not_wait_for_escaped_session_output_holders \
            --nocapture 2>/dev/null &
          ;;
        stderr)
          "$DOT_TEST_PROVIDER_PYTHON" "$DOT_TEST_PROVIDER_ESCAPE_HELPER" \
            --exact provider_exit_does_not_wait_for_escaped_session_output_holders \
            --nocapture >/dev/null &
          ;;
        *) exit 24 ;;
      esac
      ready_deadline=$((SECONDS + 10))
      until [[ -s $DOT_TEST_PROVIDER_ESCAPE_PID ]]; do
        ((SECONDS < ready_deadline)) || exit 25
        sleep 0.01
      done
      if [[ -n ${DOT_TEST_PROVIDER_ESCAPE_RELEASE:-} ]]; then
        until [[ -e $DOT_TEST_PROVIDER_ESCAPE_RELEASE ]]; do
          ((SECONDS < ready_deadline)) || exit 26
          sleep 0.01
        done
        # Keep the provider alive while its escaped writer fills the capture.
        # A correct bounded relay stops this provider before the fixture's own
        # deadline; a regression remains bounded and fails `wait_bounded`.
        while ((SECONDS < ready_deadline)); do sleep 0.01; done
        exit 27
      fi
      exit 0
    fi
    if [[ ${DOT_TEST_PROVIDER_PROMPT:-0} == 1 ]]; then
      [[ -p ${SHDEPS_PROGRESS_PROMPT_ACK:-} ]] || exit 21
      "$DOT_TEST_PROVIDER_PYTHON" "$DOT_TEST_PROVIDER_PROMPT_HELPER" normal \
        "$SHDEPS_PROGRESS_PROMPT_ACK" \
        "$DOT_TEST_PROVIDER_PROMPT_RECORD.reader-ready" \
        "$DOT_TEST_PROVIDER_PROMPT_RECORD" || exit $?
      # Stay in the prompt (like sudo waiting for a password) long enough
      # for a heartbeat to come due, then resume with a rendered event.
      # Act like sudo on the terminal after a wrong first password: ask with
      # echo off, echo back on through the failure delay, ask again, then a
      # long quiet install with no event.
      # Like sudo, echo goes off before each question is printed. A third
      # question comes long after the row is back (another sudo call).
      if [[ ${DOT_TEST_PROVIDER_PROMPT_ECHO:-0} == 1 ]]; then
        sleep 0.3
        stty -echo </dev/tty
        printf '[sudo] password: ' >/dev/tty
        sleep 1
        stty echo </dev/tty
        printf '\nSorry, try again.\n' >/dev/tty
        sleep 1
        stty -echo </dev/tty
        printf '[sudo] password: ' >/dev/tty
        sleep 0.5
        stty echo </dev/tty
        printf '\n' >/dev/tty
        sleep 4
        printf '%s\n' 'install finished' >&2
        # Let dot's relay deliver that line before writing straight to the
        # terminal again.
        sleep 0.5
        stty -echo </dev/tty
        printf '[sudo] password again: ' >/dev/tty
        printf '%s\n' '{"event":"waiting","label":"GitHub","name":"tool","done":1,"total":2}'
        sleep 1.5
        stty echo </dev/tty
        printf 'answered\n' >/dev/tty
      fi
      if [[ -n ${DOT_TEST_PROVIDER_PROMPT_HOLD:-} ]]; then
        sleep "$DOT_TEST_PROVIDER_PROMPT_HOLD"
        printf '%s\n' '{"event":"phase","label":"Installing","done":1,"total":2}'
      fi
    fi
    if [[ ${DOT_TEST_PROVIDER_PROMPT_AFTER_SIGNAL:-0} == 1 ]]; then
      [[ -p ${SHDEPS_PROGRESS_PROMPT_ACK:-} ]] || exit 21
      exec "$DOT_TEST_PROVIDER_PYTHON" "$DOT_TEST_PROVIDER_PROMPT_HELPER" after-signal \
        "$SHDEPS_PROGRESS_PROMPT_ACK" \
        "$DOT_TEST_PROVIDER_PROMPT_RECORD.reader-ready" \
        "$DOT_TEST_PROVIDER_PROMPT_RECORD"
    fi
    printf '%s\n' "${DOT_SHDEPS_PRUNE-unset}" >"$DOT_TEST_PROVIDER_PRUNE_RECORD.update-env"
    printf '%s\n' "${DOT_UPDATE_WARNED-unset}" >"$DOT_TEST_PROVIDER_PRUNE_RECORD.update-warned"
    printf 'force=%s quiet=%s nested=%s jobs=%s\n' \
      "${SHDEPS_FORCE:-0}" "${SHDEPS_QUIET:-0}" "${SHDEPS_NESTED:-0}" "${SHDEPS_JOBS:-unset}" \
      >"$DOT_TEST_PROVIDER_RECORD"
    if [[ ${DOT_TEST_PROVIDER_RECORD_TTL:-0} == 1 ]]; then
      printf 'ttl=%s\n' "${SHDEPS_SELF_UPDATE_TTL:-unset}" >>"$DOT_TEST_PROVIDER_RECORD"
    fi
    if [[ ${DOT_TEST_PROVIDER_RECORD_PATH:-0} == 1 ]]; then
      printf 'path=%s\n' "${PATH%%:*}" >>"$DOT_TEST_PROVIDER_RECORD"
    fi
    if [[ ${DOT_TEST_RECORD_BINARY_MARKER:-0} == 1 ]]; then
      printf 'binary=%s\n' "${DOT_TEST_BINARY_MARKER:-default}" >>"$DOT_TEST_PROVIDER_RECORD"
    fi
    if [[ -n ${DOT_TEST_PROVIDER_ENV_RECORD:-} ]]; then
      printf 'token=%s log=%s once=%s expected=%s started=%s\n' "${DOT_UPDATE_LOCK_TOKEN:+set}" \
        "${SHDEPS_LOG_LEVEL:-unset}" "${DOT_REEXEC_ONCE:-unset}" \
        "${DOT_REEXEC_EXPECTED_REVISION:-unset}" "${DOT_REEXEC_STARTED:-unset}" \
        >>"$DOT_TEST_PROVIDER_ENV_RECORD"
    fi
    if [[ -n ${DOT_TEST_PROVIDER_PARENT_RECORD:-} ]]; then
      printf '%s|%s\n' "$PPID" "$(ps -ww -o args= -p "$PPID")" >>"$DOT_TEST_PROVIDER_PARENT_RECORD"
    fi
    if [[ -n ${DOT_TEST_PROVIDER_LOCK_OWNER:-} ]]; then
      { cat "$DOT_TEST_PROVIDER_LOCK_OWNER" 2>/dev/null || printf 'NO-LOCK\n'; printf -- '--\n'; } \
        >>"$DOT_TEST_PROVIDER_LOCK_RECORD"
    fi
    if [[ -n ${DOT_TEST_PROVIDER_STEAL_LOCK:-} && ! -e $DOT_TEST_PROVIDER_STEAL_LOCK.done ]]; then
      : >"$DOT_TEST_PROVIDER_STEAL_LOCK.done"
      owner=$(<"$DOT_TEST_PROVIDER_STEAL_LOCK")
      printf '%s\n' "${owner%%token*}token	stolen" >"$DOT_TEST_PROVIDER_STEAL_LOCK"
    fi
    if [[ -n ${DOT_TEST_PROVIDER_APPEND_CONFIG:-} && ! -e $HOME/.config/dot/config.appended ]]; then
      : >"$HOME/.config/dot/config.appended"
      printf '%s\n' "$DOT_TEST_PROVIDER_APPEND_CONFIG" >>"$HOME/.config/dot/config"
    fi
    if [[ -n ${DOT_TEST_PROVIDER_INODE_OF:-} ]]; then
      ls -i "$DOT_TEST_PROVIDER_INODE_OF" >"$DOT_TEST_PROVIDER_INODE_RECORD"
    fi
    if [[ -n ${DOT_TEST_PROVIDER_PLANT:-} ]]; then
      (umask 077 && printf '%s\n' 'planted' >"$DOT_TEST_PROVIDER_PLANT")
    fi
    if [[ -n ${DOT_TEST_PROVIDER_REPLACE:-} ]]; then
      # Like a dependency install that relinks its own binary over a path
      # an overlay owns: a symlink to the raw binary, a regular file, or
      # nothing at all.
      rm -f "$DOT_TEST_PROVIDER_REPLACE"
      case ${DOT_TEST_PROVIDER_REPLACE_WITH:-} in
        link:*) ln -s "${DOT_TEST_PROVIDER_REPLACE_WITH#link:}" "$DOT_TEST_PROVIDER_REPLACE" ;;
        file) printf '%s\n' 'provider copy' >"$DOT_TEST_PROVIDER_REPLACE" ;;
        absent) ;;
        *) exit 28 ;;
      esac
    fi
    if [[ -n ${DOT_TEST_PROVIDER_RELEASES:-} ]]; then
      IFS=: read -ra releases <<<"$DOT_TEST_PROVIDER_RELEASES"
      for release in "${releases[@]}"; do
        [[ -d $release ]] || continue
        mv "$DOT_SOURCE_ROOT" "$release.replaced"
        mv "$release" "$DOT_SOURCE_ROOT"
        break
      done
    fi
    advance=0
    generation=1
    if [[ ${DOT_TEST_PROVIDER_ADVANCE_TWICE:-0} == 1 ]]; then
      generation=$(($(cat "$DOT_TEST_PROVIDER_ADVANCED" 2>/dev/null || printf 0) + 1))
      [[ $generation -le 2 ]] && advance=1
    elif [[ ${DOT_TEST_PROVIDER_ADVANCE_SOURCE:-0} == 1 && ! -e $DOT_TEST_PROVIDER_ADVANCED ]]; then
      advance=1
    fi
    if [[ $advance == 1 ]]; then
      printf '%s\n' "$generation" >"$DOT_TEST_PROVIDER_ADVANCED"
      printf 'advanced %s\n' "$generation" >"$DOT_SOURCE_ROOT/provider-generation"
      git -C "$DOT_SOURCE_ROOT" add provider-generation
      git -C "$DOT_SOURCE_ROOT" -c core.hooksPath=/dev/null commit -qm provider-generation
    fi
    if [[ -n ${DOT_TEST_PROVIDER_FATAL:-} ]]; then
      # Shdeps' own fatal error: no item event, warnings first, then the
      # cause as the last stderr line.
      printf '%s\n' 'warning: an earlier, unrelated warning' "$DOT_TEST_PROVIDER_FATAL" '' >&2
      exit 1
    fi
    if [[ ${DOT_TEST_PROVIDER_FAIL:-0} == 1 ]]; then
      if [[ ${SHDEPS_PROGRESS:-} == jsonl ]]; then
        printf '%s\n' \
          '{"event":"item","group":"cargo","status":"failed","name":"ripgrep","detail":"network unavailable"}' \
          '{"event":"group_summary","group":"cargo","label":"Cargo","status":"failed","changed":0,"warnings":0,"current":0,"skipped":0,"failed":1,"elapsed_ms":12}' \
          '{"event":"summary","status":"failed","changed":0,"warnings":0,"current":0,"skipped":0,"failed":1}'
      fi
      exit 9
    elif [[ ${SHDEPS_PROGRESS:-} == jsonl ]]; then
      if [[ ${DOT_TEST_PROVIDER_LARGE_OUTPUT:-0} == 1 ]]; then
        printf '%300000s\n' x
        printf '%300000s\n%s\n' y 'provider stderr tail' >&2
      fi
      if [[ ${DOT_TEST_PROVIDER_MIDSTAGE_STDERR:-0} == 1 ]]; then
        # A diagnostic written while the Tools row is live, in two
        # fragments the way an unbuffered writer emits one formatted line.
        printf '%s\n' '{"event":"phase","label":"Resolving","done":1,"total":2}'
        sleep 0.3
        printf 'error: ' >&2
        sleep 0.3
        printf '%s\n' 'provider diagnostic' >&2
        sleep 0.3
      fi
      if [[ ${DOT_TEST_PROVIDER_VERBOSE_EVENTS:-0} == 1 ]]; then
        printf '%s\n' \
          '{"event":"phase","label":"Resolving","done":1,"total":2}' \
          '{"event":"warning","status":"warning","detail":"provider warning"}'
      fi
      item_name='ripgrep'
      item_detail='installed'
      [[ ${DOT_TEST_PROVIDER_ESCAPED_EVENT:-0} != 1 ]] || item_name='caf\u00e9'
      [[ ${DOT_TEST_PROVIDER_ESCAPED_QUOTE_DETAIL:-0} != 1 ]] || item_detail='said \"hello\" tail'
      printf '%s\n' \
        "{\"event\":\"item\",\"group\":\"cargo\",\"status\":\"changed\",\"name\":\"$item_name\",\"detail\":\"$item_detail\"}" \
        '{"event":"group_summary","group":"cargo","label":"Cargo","status":"changed","changed":1,"warnings":0,"current":0,"skipped":0,"failed":0,"elapsed_ms":12}' \
        '{"event":"summary","status":"changed","changed":1,"warnings":0,"current":0,"skipped":0,"failed":0}'
    fi
    if [[ ${DOT_TEST_PROVIDER_SIGNAL_DURING_TEARDOWN:-0} == 1 ]]; then
      kill -TERM -- "-$teardown_descendant"
      wait "$teardown_descendant" 2>/dev/null || true
    fi
    ;;
  prune)
    if [[ -n ${DOT_TEST_PROVIDER_PRUNE_POST_EXIT_HOLD:-} ]]; then
      export DOT_TEST_PROVIDER_POST_EXIT_HOLD=$DOT_TEST_PROVIDER_PRUNE_POST_EXIT_HOLD
      exec "$DOT_TEST_PROVIDER_PYTHON" "$DOT_TEST_PROVIDER_POST_EXIT_HELPER"
    fi
    shift
    printf 'args=%s quiet=%s nested=%s conf=%s prune_env=%s force=%s\n' "$*" "${SHDEPS_QUIET:-0}" \
      "${SHDEPS_NESTED:-0}" "${SHDEPS_CONF_DIR:-unset}" "${DOT_SHDEPS_PRUNE-unset}" \
      "${SHDEPS_FORCE:-0}" \
      >>"$DOT_TEST_PROVIDER_PRUNE_RECORD"
    printf '%s\n' '  old-tool removed'
    if [[ ${DOT_TEST_PROVIDER_PRUNE_FLOOD:-0} == 1 ]]; then
      printf -v flood '%8192s' ''
      for ((chunk = 0; chunk < 256; chunk++)); do
        printf '%s\n' "$flood"
      done
      printf '%s\n' 'finished' >"$DOT_TEST_PROVIDER_PRUNE_RECORD.finished"
    fi
    [[ -z ${DOT_TEST_PROVIDER_PRUNE_WARNING:-} ]] ||
      printf '  warning: %s\n' "$DOT_TEST_PROVIDER_PRUNE_WARNING" >&2
    exit "${DOT_TEST_PROVIDER_PRUNE_EXIT:-0}"
    ;;
  *) exit 2 ;;
esac
"#,
        );
        write_exec(
            &provider.join("prompt-provider.py"),
            br#"#!/usr/bin/env python3
import os
import select
import signal
import sys
import time
from pathlib import Path

mode, fifo, ready, record = sys.argv[1:5]
fd = os.open(fifo, os.O_RDONLY | os.O_NONBLOCK)
Path(ready).write_text("ready", encoding="ascii")

def prompt(newline=True):
    payload = b'{"event":"prompt","status":"running","detail":"waiting"}'
    os.write(1, payload + (b"\n" if newline else b""))

def acknowledgement(timeout=2.0):
    poller = select.poll()
    poller.register(fd, select.POLLIN)
    deadline = time.monotonic() + timeout
    data = b""
    while time.monotonic() < deadline:
        events = poller.poll(max(1, int(min(0.05, deadline - time.monotonic()) * 1000)))
        if not events:
            continue
        chunk = os.read(fd, 4096)
        if not chunk:
            continue
        data += chunk
        if b"\n" in data:
            return data.split(b"\n", 1)[0]
    return None

if mode == "normal":
    prompt()
    token = acknowledgement()
    if token != b"ready":
        raise SystemExit(22)
    Path(record).write_bytes(token + b"\n")
    raise SystemExit(0)
if mode == "final":
    release, pid_file, exit_code, newline = sys.argv[5:9]
    Path(record).write_text(fifo + "\n", encoding="utf-8")
    Path(pid_file).write_text(f"{os.getpid()}\n", encoding="ascii")
    deadline = time.monotonic() + 10
    while not Path(release).exists():
        if time.monotonic() >= deadline:
            raise SystemExit(22)
        time.sleep(0.01)
    prompt(newline == "1")
    raise SystemExit(int(exit_code))
if mode == "after-signal":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    signal.signal(signal.SIGINT, signal.SIG_IGN)
    dot_pid = os.getppid()
    os.kill(dot_pid, signal.SIGSTOP)
    prompt()
    os.kill(dot_pid, signal.SIGINT)
    os.kill(dot_pid, signal.SIGCONT)
    token = acknowledgement()
    if token is not None:
        Path(record).write_bytes(token + b"\n")
    for _ in range(300):
        time.sleep(1)
raise SystemExit(2)
"#,
        );
        let digest = dot::shdeps::sha256_file(&installer).expect("installer digest");
        std::fs::write(
            root.join("support/shdeps.lock"),
            format!(
                "revision=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\ninstall_sha256={digest}\nabi=1\n"
            ),
        )
        .expect("provider lock");
        std::fs::write(
            home.join(".config/dot/config"),
            b"version=1\ndependency_provider=shdeps\nshdeps_update_policy=pinned\n",
        )
        .expect("dot config");
        if layout == Layout::Checkout {
            git(&root, &["init", "-q"]);
            git(&root, &["config", "user.name", "fixture"]);
            git(&root, &["config", "user.email", "fixture@example.invalid"]);
            git(&root, &["add", "support/shdeps.lock"]);
            git(&root, &["commit", "-qm", "fixture"]);
        }
        Self {
            _scratch: scratch,
            root,
            binary,
            home,
            state,
            provider,
        }
    }

    fn command(&self) -> Command {
        self.command_for("update")
    }

    /// Stage a release root the provider fixture can swap in for the
    /// installed one (`DOT_TEST_PROVIDER_RELEASES`), like Shdeps' atomic
    /// directory switch. `binary` false leaves the new release without its
    /// executable.
    fn stage_release(&self, name: &str, commit: &str, binary: bool) -> PathBuf {
        let staged = self._scratch.path().join(name);
        copy_tree(
            &self.root.join("lib/dot/public"),
            &staged.join("lib/dot/public"),
        );
        std::fs::create_dir_all(staged.join("support")).expect("staged support");
        std::fs::copy(
            self.root.join("support/shdeps.lock"),
            staged.join("support/shdeps.lock"),
        )
        .expect("staged provider lock");
        write_release_metadata(&staged, commit);
        if binary {
            dot_test_support::copy_dot_binary(
                Path::new(env!("CARGO_BIN_EXE_dot")),
                &staged.join("dot"),
            )
            .expect("staged release binary");
        }
        staged
    }

    /// Declare a Git overlay `dev` whose `home/` tree holds `rels`, served
    /// from a local bare remote, and return the target the first one's
    /// home link reads once linked (the relative form Dot records for Git
    /// overlays).
    fn with_overlay_files(&self, rels: &[&str]) -> String {
        let seed = self._scratch.path().join("dev-seed");
        for rel in rels {
            let file = seed.join("home").join(rel);
            std::fs::create_dir_all(file.parent().expect("overlay file parent"))
                .expect("overlay seed tree");
            std::fs::write(&file, b"overlay file\n").expect("overlay file");
        }
        git(&seed, &["init", "-q", "-b", "main"]);
        git(&seed, &["add", "-A"]);
        git(
            &seed,
            &[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "seed",
            ],
        );
        let origin = self._scratch.path().join("dev.git");
        let output = dot_test_support::git()
            .arg("clone")
            .arg("-q")
            .arg("--bare")
            .arg(&seed)
            .arg(&origin)
            .stdin(Stdio::null())
            .output()
            .expect("clone overlay remote");
        assert!(
            output.status.success(),
            "clone overlay remote: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let descriptors = self.home.join(".config/dot/overlays.d");
        std::fs::create_dir_all(&descriptors).expect("overlay descriptors");
        std::fs::write(
            descriptors.join("10-dev.conf"),
            format!("url=file://{}\n", origin.display()),
        )
        .expect("overlay descriptor");
        let rel = rels[0];
        let depth = rel.matches('/').count();
        format!("{}.dotfiles-dev/home/{rel}", "../".repeat(depth))
    }

    /// Install one merge hook (`merge()` body in `script`) and enable
    /// extensions in the fixture config. Hooks run on the source root's
    /// public hook runtime, so the fixture root receives the real one.
    fn with_merge_hook(&self, script: &[u8]) {
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("lib/dot/public"),
            &self.root.join("lib/dot/public"),
        );
        let extensions = self.home.join("extensions");
        let hooks = extensions.join("merge-hooks.d");
        std::fs::create_dir_all(&hooks).expect("merge-hook directory");
        std::fs::write(hooks.join("10-record.sh"), script).expect("merge hook");
        for path in [&extensions, &hooks, &hooks.join("10-record.sh")] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .expect("private extension path");
        }
        std::fs::write(
            self.home.join(".config/dot/config"),
            b"version=1\ndependency_provider=shdeps\nshdeps_update_policy=pinned\nextension_api=1\nextensions_dir=$HOME/extensions\n",
        )
        .expect("extension config");
    }

    fn command_for(&self, subcommand: &str) -> Command {
        self.command_via(&self.binary, subcommand)
    }

    /// [`Self::command_for`] launching the fixture's Dot through `program`
    /// (for example a launcher symlink).
    fn command_via(&self, program: &Path, subcommand: &str) -> Command {
        let mut command = Command::new(program);
        let path = std::env::var_os("PATH").unwrap_or_default();
        let fixture_python = fixture_python();
        command
            .arg(subcommand)
            .env_clear()
            .env("LC_ALL", "C")
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", "")
            .env("XDG_STATE_HOME", &self.state)
            .env("DOT_SOURCE_ROOT", self.home.join("untrusted-source-root"))
            .env("DOT_DEPENDENCY_PROVIDER", "shdeps")
            .env("DOT_SHDEPS_UPDATE_POLICY", "pinned")
            .env("DOT_UPDATE_JOBS", "2")
            .env("SHDEPS_LIB", self.provider.join("shdeps.sh"))
            .env("SHDEPS_DIR", &self.provider)
            .env("DOT_TEST_PROVIDER_DIR", &self.provider)
            .env(
                "DOT_TEST_PROVIDER_PROMPT_HELPER",
                self.provider.join("prompt-provider.py"),
            )
            .env("DOT_TEST_PROVIDER_PYTHON", fixture_python)
            .env(
                "DOT_TEST_PROVIDER_RECORD",
                self.home.join("provider-record"),
            )
            .env(
                "DOT_TEST_PROVIDER_PRUNE_RECORD",
                self.home.join("prune-record"),
            )
            .env("DOT_BASH", dot_test_support::bash())
            // Bash fills an absent SHELL with its own path. Pin it explicitly
            // so both engines produce the same final reload hint.
            .env("SHELL", dot_test_support::bash())
            .env("GIT_AUTHOR_NAME", "fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "/bin/false")
            .env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes")
            .env("GIT_CONFIG_COUNT", "3")
            .env("GIT_CONFIG_KEY_0", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_0", "/dev/null")
            .env("GIT_CONFIG_KEY_1", "commit.gpgSign")
            .env("GIT_CONFIG_VALUE_1", "false")
            .env("GIT_CONFIG_KEY_2", "tag.gpgSign")
            .env("GIT_CONFIG_VALUE_2", "false")
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn development_git_path(&self) -> std::ffi::OsString {
        let bin = self._scratch.path().join("development-git-bin");
        std::fs::create_dir_all(&bin).expect("development Git bin");
        // The TERM-ignoring `block` query gives up after at least 300s, far
        // past these tests' deadlines, and then fails instead of running
        // the real query.
        write_exec(
            &bin.join("git"),
            br#"#!/bin/sh
[ -z "${DOT_TEST_DEVELOPMENT_GIT_TRACE:-}" ] || printf '%s\n' "$*" >>"$DOT_TEST_DEVELOPMENT_GIT_TRACE"
case " $* " in
  *" -C $DOT_TEST_DEVELOPMENT_CHECKOUT "*) ;;
  *) exec "$DOT_TEST_REAL_GIT" "$@" ;;
esac
case " $* " in
  *" $DOT_TEST_DEVELOPMENT_GIT_QUERY "*) ;;
  *) exec "$DOT_TEST_REAL_GIT" "$@" ;;
esac
case ${DOT_TEST_DEVELOPMENT_GIT_MODE:-} in
  block)
    trap '' TERM
    printf '%s\n' "$$" >"$DOT_TEST_DEVELOPMENT_GIT_READY"
    i=0
    while [ "$i" -lt 300 ]; do sleep 1; i=$((i + 1)); done
    exit 1
    ;;
  overflow)
    trap ': >"$DOT_TEST_DEVELOPMENT_GIT_STOPPED"; exit 143' TERM
    printf '%s\n' "$$" >"$DOT_TEST_DEVELOPMENT_GIT_READY"
    chunk='xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'
    while :; do
      printf '%s' "$chunk"
    done
    ;;
esac
exec "$DOT_TEST_REAL_GIT" "$@"
"#,
        );
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        std::env::join_paths(paths).expect("development Git PATH")
    }

    fn curl_path(&self) -> std::ffi::OsString {
        let bin = self.home.join("fixture-bin");
        std::fs::create_dir_all(&bin).expect("curl bin");
        write_exec(
            &bin.join("curl"),
            br#"#!/usr/bin/env bash
out=''
url=''
while [[ $# -gt 0 ]]; do
  case $1 in
    -o) out=$2; shift 2 ;;
    http*) url=$1; shift ;;
    *) shift ;;
  esac
done
printf '%s\n' "$url" >"$DOT_TEST_CURL_RECORD"
cp "$DOT_TEST_PROVIDER_DIR/install.sh" "$out"
"#,
        );
        let current = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&current));
        std::env::join_paths(paths).expect("fixture PATH")
    }

    fn failing_curl_path(&self) -> std::ffi::OsString {
        let bin = self.home.join("failing-bin");
        std::fs::create_dir_all(&bin).expect("failing curl bin");
        write_exec(
            &bin.join("curl"),
            b"#!/bin/sh\n[ -z \"${DOT_TEST_CURL_PID:-}\" ] || printf '%s\\n' \"$$\" >\"$DOT_TEST_CURL_PID\"\n[ -z \"${DOT_TEST_CURL_DIAGNOSTIC:-}\" ] || printf 'curl diagnostic\\n' >&2\nprintf 'attempt\\n' >>\"$DOT_TEST_CURL_RECORD\"\nexit 22\n",
        );
        let current = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&current));
        std::env::join_paths(paths).expect("fixture PATH")
    }

    fn adversarial_curl_path(&self) -> std::ffi::OsString {
        let bin = self.home.join("adversarial-curl-bin");
        std::fs::create_dir_all(&bin).expect("adversarial curl bin");
        // This curl ignores TERM, so it gives up on its own after at least
        // 300s, far past these tests' deadlines.
        write_exec(
            &bin.join("curl"),
            br#"#!/bin/sh
trap '' TERM
printf '%s\n' "$$" >"$DOT_TEST_CURL_PID"
case ${DOT_TEST_CURL_MODE:-flood} in
  flood)
    head -c 629145 /dev/zero
    head -c 629145 /dev/zero >&2
    ;;
  backpressure-timeout)
    head -c 262144 /dev/zero
    printf '%s\n' ready >"$DOT_TEST_CURL_FLOOD_READY"
    ;;
  stall) ;;
  *) exit 2 ;;
esac
i=0
while [ "$i" -lt 300 ]; do sleep 1; i=$((i + 1)); done
"#,
        );
        let current = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&current));
        std::env::join_paths(paths).expect("adversarial curl PATH")
    }

    fn signal_helper(&self) -> PathBuf {
        let helper = self.home.join("signal-helper.py");
        dot_test_support::publish_fixture_executable(
            &helper,
            br#"#!/usr/bin/env python3
import os
import signal
import time
import sys

if sys.argv[1:] == ["--dot-fixture-ready"]:
    raise SystemExit(0)

dot_pid = int(sys.argv[1])
pid_file = sys.argv[2]
signal_file = sys.argv[3]
owned = {signal.SIGHUP, signal.SIGINT, signal.SIGQUIT, signal.SIGTERM}
signal.pthread_sigmask(signal.SIG_BLOCK, owned)
with open(pid_file, "w", encoding="ascii") as marker:
    marker.write(f"{os.getpid()}\n")
release = os.environ.get("DOT_TEST_PROVIDER_SIGNAL_RELEASE")
if release:
    deadline = time.monotonic() + 10
    while not os.path.exists(release):
        if time.monotonic() >= deadline:
            raise SystemExit(27)
        time.sleep(0.01)
os.kill(dot_pid, signal.SIGINT)
received = signal.sigwait(owned)
with open(signal_file, "w", encoding="ascii") as marker:
    marker.write(f"{int(received)}\n")
"#,
        )
        .expect("signal helper executable");
        helper
    }

    fn signal_curl_path(&self) -> std::ffi::OsString {
        let bin = self.home.join("signal-curl-bin");
        std::fs::create_dir_all(&bin).expect("signal curl bin");
        write_exec(
            &bin.join("curl"),
            br#"#!/bin/sh
printf 'attempt\n' >>"$DOT_TEST_CURL_RECORD"
exec "$DOT_TEST_PROVIDER_SIGNAL_HELPER" "$PPID" \
  "$DOT_TEST_PROVIDER_SIGNAL_PID" "$DOT_TEST_PROVIDER_SIGNAL_RECORD"
"#,
        );
        let current = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&current));
        std::env::join_paths(paths).expect("signal curl PATH")
    }

    fn escaped_curl_path(&self) -> std::ffi::OsString {
        let bin = self.home.join("escaped-curl-bin");
        std::fs::create_dir_all(&bin).expect("escaped curl bin");
        write_exec(
            &bin.join("curl"),
            br#"#!/bin/sh
printf 'attempt\n' >>"$DOT_TEST_CURL_RECORD"
"$DOT_TEST_PROVIDER_PYTHON" "$DOT_TEST_PROVIDER_ESCAPE_HELPER" >/dev/null &
ready=0
while [ "$ready" -lt 1000 ]; do
  [ -s "$DOT_TEST_PROVIDER_ESCAPE_PID" ] && break
  ready=$((ready + 1))
  sleep 0.01
done
[ -s "$DOT_TEST_PROVIDER_ESCAPE_PID" ] || exit 28
out=''
while [ "$#" -gt 0 ]; do
  case $1 in
    -o) out=$2; shift 2 ;;
    *) shift ;;
  esac
done
cp "$DOT_TEST_PROVIDER_DIR/install.sh" "$out"
"#,
        );
        let current = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&current));
        std::env::join_paths(paths).expect("escaped curl PATH")
    }

    /// A curl that gives the next of `DOT_TEST_CURL_ANSWERS` at every call and
    /// the last one from then on: an HTTP status, `000` for a proxy that
    /// refuses the connection, `corrupt` for a wrong file, or `stall`.
    fn answering_curl_path(&self) -> std::ffi::OsString {
        let bin = self.home.join("answering-curl-bin");
        std::fs::create_dir_all(&bin).expect("answering curl bin");
        write_exec(
            &bin.join("curl"),
            br#"#!/bin/sh
printf 'attempt\n' >>"$DOT_TEST_CURL_RECORD"
call=$(($(wc -l <"$DOT_TEST_CURL_RECORD")))
out='' format='' variable='%{http_code}'
while [ "$#" -gt 0 ]; do
  case $1 in
    -o) out=$2; shift 2 ;;
    --write-out) format=$2; shift 2 ;;
    *) shift ;;
  esac
done
set -- $DOT_TEST_CURL_ANSWERS
while [ "$call" -gt 1 ] && [ "$#" -gt 1 ]; do shift; call=$((call - 1)); done
answer=$1
case $answer in
  stall) exec sleep 30 ;;
  corrupt) printf 'not the installer\n' >"$out"; answer=200 ;;
  200) cp "$DOT_TEST_PROVIDER_DIR/install.sh" "$out" ;;
esac
printf '%s' "${format%"$variable"}$answer"
case $answer in
  200) ;;
  000) echo 'curl: (56) CONNECT tunnel failed, response 503' >&2; exit 56 ;;
  *) echo "curl: (22) The requested URL returned error: $answer" >&2; exit 22 ;;
esac
"#,
        );
        let current = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&current));
        std::env::join_paths(paths).expect("answering curl PATH")
    }

    /// An update that has to download the installer from `answering_curl_path`.
    fn answered_download(&self, answers: &str) -> Command {
        let tmp = self.home.join("tmp");
        std::fs::create_dir(&tmp).expect("temporary directory");
        let mut command = self.command();
        command
            .env("TMPDIR", &tmp)
            .env_remove("SHDEPS_LIB")
            .env("SHDEPS_DIR", self.home.join("missing-managed"))
            .env("SHDEPS_GIT_DEV_DIR", self.home.join("missing-dev"))
            .env("PATH", self.answering_curl_path())
            .env("DOT_TEST_CURL_RECORD", self.home.join("curl-record"))
            .env("DOT_TEST_CURL_ANSWERS", answers)
            .env("_DOT_SHDEPS_DOWNLOAD_RETRY_DELAY_SECONDS", "0");
        command
    }

    /// Downloads that `answered_download` tried so far.
    fn download_tries(&self) -> usize {
        std::fs::read_to_string(self.home.join("curl-record"))
            .map_or(0, |record| record.lines().count())
    }

    fn assert_no_download_temporaries(&self, name: &str) {
        let left: Vec<_> = std::fs::read_dir(self.home.join("tmp"))
            .expect("temporary directory")
            .map(|entry| entry.expect("temporary entry").file_name())
            .collect();
        assert!(left.is_empty(), "{name} left {left:?}");
    }

    /// Finite writer whose inherited lease stays open until its post-exit
    /// output is drained. Waiting for ESRCH gates the flood on Dot reaping the
    /// provider, so live-output draining cannot accidentally satisfy the test.
    fn post_exit_output_helper(&self) -> PathBuf {
        let helper = self.home.join("post-exit-output-helper.py");
        write_exec(
            &helper,
            br#"#!/usr/bin/env python3
import os
import select
import time
from pathlib import Path

leader = os.getpid()
prompt_path = os.environ.get("DOT_TEST_PROVIDER_POST_EXIT_PROMPT_PATH")
if prompt_path:
    reader = os.open(os.environ["SHDEPS_PROGRESS_PROMPT_ACK"], os.O_RDONLY | os.O_NONBLOCK)
    Path(prompt_path).write_text(os.environ["SHDEPS_PROGRESS_PROMPT_ACK"], encoding="utf-8")
    deadline = time.monotonic() + 10
    while not Path(os.environ["DOT_TEST_PROVIDER_POST_EXIT_RELEASE"]).exists():
        if time.monotonic() >= deadline:
            os._exit(22)
        time.sleep(0.001)
if os.fork():
    os._exit(130 if prompt_path else 0)
deadline = time.monotonic() + 5
while True:
    try:
        os.kill(leader, 0)
    except ProcessLookupError:
        break
    if time.monotonic() >= deadline:
        os._exit(23)
    time.sleep(0.001)
hold = os.environ.get("DOT_TEST_PROVIDER_POST_EXIT_HOLD")
if hold:
    # Cooperatively stop on both assertion failure and normal completion;
    # tests must not signal an already orphaned PID without stable authority.
    while not Path(hold).exists() and time.monotonic() < deadline:
        time.sleep(0.001)
    os._exit(0)
stream = os.environ["DOT_TEST_PROVIDER_POST_EXIT_STREAM"]
fd = 1 if stream == "stdout" else 2
os.set_blocking(fd, False)
line = b"lease-flush:" + b"x" * 8192
if stream == "stdout":
    line = b'{"event":"warning","status":"warning","detail":"' + line + b'"}'
payload = (line + b"\n") * 64
if prompt_path:
    payload += b'{"event":"prompt","status":"running","detail":"waiting"}\n'
offset = 0
try:
    while offset < len(payload):
        if time.monotonic() >= deadline:
            os._exit(24)
        try:
            offset += os.write(fd, payload[offset:])
        except BlockingIOError:
            select.select([], [fd], [], 0.01)
except BrokenPipeError:
    os._exit(25)
Path(os.environ["DOT_TEST_PROVIDER_POST_EXIT_DONE"]).write_text("finished\n", encoding="ascii")
os._exit(0)
"#,
        );
        helper
    }

    /// Long-lived escaped-output holder. Callers must spawn it via
    /// `DOT_TEST_PROVIDER_PYTHON`, never through its `env python3` shebang: a
    /// PATH `python3` may be a launcher that forks the real interpreter and
    /// waits, keeping inherited descriptors (like the session lease) open in
    /// the waiting parent for the holder's whole lifetime.
    fn escaped_output_helper(&self) -> PathBuf {
        let helper = self.home.join("escaped-output-helper.py");
        write_exec(
            &helper,
            br#"#!/usr/bin/env python3
import os
import signal
import time

for handled in (signal.SIGHUP, signal.SIGINT, signal.SIGQUIT, signal.SIGTERM):
    signal.signal(handled, signal.SIG_IGN)
os.setsid()
if os.environ.get("DOT_TEST_PROVIDER_ESCAPE_OUTPUT") == "1":
    # A foreground-provider escapee is outside Dot's owned session, so Dot
    # must neither signal it nor wait for it. Model the well-behaved daemon
    # pattern (close_fds): keep only stdio, cooperatively releasing the
    # owned-session lease so provider teardown can prove descendant exit.
    # Preparation-path escapees keep the lease so owned-session teardown can
    # attribute and reap them instead.
    try:
        ceiling = os.sysconf("SC_OPEN_MAX")
    except (AttributeError, ValueError, OSError):
        ceiling = 256
    os.closerange(3, ceiling)
with open(os.environ["DOT_TEST_PROVIDER_ESCAPE_PID"], "w", encoding="ascii") as marker:
    marker.write(f"{os.getpid()}\n")
stream = os.environ.get("DOT_TEST_PROVIDER_ESCAPE_FLOOD")
deadline = time.monotonic() + float(os.environ.get("DOT_TEST_PROVIDER_ESCAPE_LIFETIME", "30"))
release = os.environ.get("DOT_TEST_PROVIDER_ESCAPE_RELEASE")
while release and not os.path.exists(release) and time.monotonic() < deadline:
    time.sleep(0.01)
if stream:
    descriptor = 1 if stream == "stdout" else 2
    try:
        while time.monotonic() < deadline:
            os.write(descriptor, b"x" * 8192)
    except BrokenPipeError:
        raise SystemExit(0)
# A test that must outlast Dot's teardown gives the holder a long lifetime,
# then asks it to leave through this file once it has made its assertions:
# portable cleanup has no stable authority to signal it.
stop = os.environ.get("DOT_TEST_PROVIDER_ESCAPE_STOP")
while time.monotonic() < deadline and not (stop and os.path.exists(stop)):
    time.sleep(min(0.01, max(0.0, deadline - time.monotonic())))
"#,
        );
        helper
    }

    /// Rebuild the inherited command path without `jq`. The provider intentionally
    /// falls back to its bootstrap JSON parser in this mode, so this must not
    /// depend on whether a host image happens to install jq.
    fn closed_tool_path(&self) -> std::ffi::OsString {
        let bin = self.home.join("without-jq-bin");
        std::fs::create_dir_all(&bin).expect("without-jq bin");
        // Build a fixture-owned allowlist instead of borrowing whole host
        // directories. Homebrew macOS splits Bash/Git from system tools such
        // as mv, id, and shasum, while Linux commonly co-locates them. Listing
        // each dependency keeps this path portable and excludes developer
        // wrappers and jq; unavailable optional helpers remain absent so the
        // native fallback owns the result.
        let bash = fixture_command("bash").expect("no-jq fixture requires `bash` in the host PATH");
        write_exec(
            &bin.join("bash"),
            format!("#!/bin/sh\nexec {} \"$@\"\n", bash.display()).as_bytes(),
        );
        for name in [
            "awk",
            "cat",
            "chmod",
            "dirname",
            "getconf",
            "git",
            "id",
            "mkdir",
            "mkfifo",
            "mktemp",
            "mv",
            "od",
            "ps",
            "python3",
            "rm",
            "rmdir",
            "sed",
            "sleep",
            "tr",
            "wc",
            "sha256sum",
            "shasum",
        ] {
            let Some(source) = fixture_command(name) else {
                continue;
            };
            // Git discovers its helper path from argv[0], so a small exec
            // wrapper is safer than a symlink into this synthetic directory.
            write_exec(
                &bin.join(name),
                format!("#!/bin/sh\nexec {} \"$@\"\n", source.display()).as_bytes(),
            );
        }
        bin.into_os_string()
    }

    /// Supply the documented jq progress-frame ABI rather than borrowing a package
    /// from the host image. The fixture emits only the documented progress
    /// records below, and this NUL frame is the documented parser ABI.
    fn jq_path(&self) -> std::ffi::OsString {
        let bin = self.home.join("jq-bin");
        std::fs::create_dir_all(&bin).expect("jq bin");
        write_exec(
            &bin.join("jq"),
            br##"#!/usr/bin/env bash
line=$(cat)
case $line in
  *'"event":"item"'*)
    printf '%s\0' item cargo '' changed installed '' '' $'caf\xc3\xa9' '' '' '' '' '' ''
    ;;
  *'"event":"group_summary"'*)
    printf '%s\0' group_summary cargo Cargo changed '' '' '' '' 1 0 0 0 0 12
    ;;
  *'"event":"summary"'*)
    printf '%s\0' summary '' '' changed '' '' '' '' 1 0 0 0 0 ''
    ;;
esac
"##,
        );
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&inherited));
        std::env::join_paths(paths).expect("jq fixture PATH")
    }

    fn development(&self, pinned: bool) -> PathBuf {
        let root = self.home.join("dev-root");
        let checkout = root.join("shdeps");
        std::fs::create_dir_all(&checkout).expect("development checkout");
        for name in ["install.sh", "shdeps.sh", "shdeps"] {
            let source = self.provider.join(name);
            let mode = std::fs::metadata(&source)
                .expect("development file mode")
                .permissions()
                .mode()
                & 0o7777;
            if mode & 0o111 != 0 {
                let body = std::fs::read(&source).expect("read development file");
                dot_test_support::install_fixture_executable(checkout.join(name), body, mode)
                    .expect("copy development file");
            } else {
                std::fs::copy(&source, checkout.join(name)).expect("copy development file");
            }
        }
        git(&checkout, &["init", "-q"]);
        git(&checkout, &["config", "user.name", "fixture"]);
        git(
            &checkout,
            &["config", "user.email", "fixture@example.invalid"],
        );
        git(
            &checkout,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/cgraf78/shdeps.git",
            ],
        );
        git(
            &checkout,
            &["add", "-f", "install.sh", "shdeps.sh", "shdeps"],
        );
        git(&checkout, &["commit", "-qm", "provider"]);
        if pinned {
            let output = dot_test_support::git()
                .arg("-C")
                .arg(&checkout)
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("development revision");
            let revision = String::from_utf8(output.stdout).expect("revision UTF-8");
            let digest = dot::shdeps::sha256_file(&checkout.join("install.sh"))
                .expect("development installer digest");
            std::fs::write(
                self.root.join("support/shdeps.lock"),
                format!(
                    "revision={}\ninstall_sha256={digest}\nabi=1\n",
                    revision.trim()
                ),
            )
            .expect("pinned development lock");
            git(&self.root, &["add", "support/shdeps.lock"]);
            git(&self.root, &["commit", "-qm", "pin-provider"]);
        } else {
            std::fs::write(checkout.join("latest-note"), b"ahead\n").expect("latest note");
            git(&checkout, &["add", "latest-note"]);
            git(&checkout, &["commit", "-qm", "ahead"]);
            std::fs::write(
                self.home.join(".config/dot/config"),
                b"version=1\ndependency_provider=shdeps\nshdeps_update_policy=latest\n",
            )
            .expect("latest config");
        }
        std::fs::set_permissions(&checkout, std::fs::Permissions::from_mode(0o755))
            .expect("checkout mode");
        std::fs::set_permissions(
            checkout.join(".git"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("git dir mode");
        root
    }
}

fn normalize_elapsed(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let elapsed = elapsed_range(body);
        if let Some(range) = elapsed {
            out.extend_from_slice(&body[..range.start]);
            // Rows right-align the time in a padded column, so on a busy host
            // every digit after the first took the place of one space.
            if body[..range.start].ends_with(b"  ") {
                out.extend(std::iter::repeat_n(b' ', range.len() - 1));
            }
            out.push(b'N');
            out.extend_from_slice(&body[range.end..]);
        } else {
            out.extend_from_slice(body);
        }
        if line.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    out
}

fn elapsed_range(line: &[u8]) -> Option<std::ops::Range<usize>> {
    for prefix in [b"Done in ".as_slice(), b"Done with errors in ".as_slice()] {
        if let Some(tail) = line.strip_prefix(prefix) {
            let digits = tail.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let suffix = &tail[digits..];
            let valid = suffix == b"s"
                || suffix == b"s."
                || suffix == b"s. Reload your shell: source ~/.bashrc"
                || suffix == b"s. Reload your shell: source ~/.zshrc";
            return (digits > 0 && valid).then_some(prefix.len()..prefix.len() + digits);
        }
    }
    let close = line.iter().position(|byte| *byte == b']')?;
    let mut counts = line.get(1..close)?.split(|byte| *byte == b'/');
    let done = counts.next()?;
    let total = counts.next()?;
    let valid_prefix = line.first() == Some(&b'[')
        && !done.is_empty()
        && done.iter().all(u8::is_ascii_digit)
        && !total.is_empty()
        && total.iter().all(u8::is_ascii_digit)
        && counts.next().is_none()
        && line.get(close + 1) == Some(&b' ');
    let start = line.iter().rposition(|byte| *byte == b' ')? + 1;
    let digits = line.get(start..)?.strip_suffix(b"s")?;
    (valid_prefix && !digits.is_empty() && digits.iter().all(u8::is_ascii_digit))
        .then_some(start..start + digits.len())
}

/// Run a closed provider fixture under the same session-aware supervisor used
/// by the public test runner.
///
/// `Command` is not cloneable, so rebuild its observable program, arguments,
/// environment, and working directory around the supervisor. This keeps the
/// fixture hermetic while ensuring a timeout terminates and reaps descendants
/// instead of abandoning a thread blocked in `Command::output`.
fn bounded_output(mut command: Command, seconds: u64) -> Output {
    bounded_output_with(&mut command, seconds, Stdio::piped(), Stdio::piped())
        .output()
        .expect("run bounded provider update")
}

/// [`bounded_output`] with stdout and stderr captured as one stream, in
/// the order the command wrote them, for tests about their interleaving.
/// Returns the exit code and the combined bytes.
///
/// Both streams share one regular file, not a pipe: `test-timeout-v1`
/// relays a pipe or socket stream through its own copier process, one per
/// stream unless it can prove both descriptors are one open file
/// description (never on macOS), and two copiers reorder the streams
/// against each other. A regular file is inherited as is, so both streams
/// write through one shared description, in exactly the command's order.
fn bounded_combined_output(mut command: Command, seconds: u64) -> (Option<i32>, Vec<u8>) {
    let scratch = TempDir::new("combined-output").expect("combined output scratch");
    let path = scratch.path().join("combined");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .expect("combined output file");
    let status = bounded_output_with(
        &mut command,
        seconds,
        Stdio::from(file.try_clone().expect("combined stdout")),
        Stdio::from(file),
    )
    .status()
    .expect("run bounded provider update");
    let bytes = std::fs::read(&path).expect("read combined output");
    (status.code(), bytes)
}

/// The [`bounded_output`] supervisor command around `command`, with the
/// given output descriptors.
fn bounded_output_with(
    command: &mut Command,
    seconds: u64,
    stdout: Stdio,
    stderr: Stdio,
) -> Command {
    let program = command.get_program().to_os_string();
    let args: Vec<_> = command.get_args().map(ToOwned::to_owned).collect();
    let env: Vec<_> = command
        .get_envs()
        .map(|(key, value)| (key.to_os_string(), value.map(ToOwned::to_owned)))
        .collect();
    let current_dir = command.get_current_dir().map(Path::to_path_buf);
    let mut bounded =
        Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("lib/dot/public/test-timeout-v1"));
    bounded
        .arg(format!("{seconds}s"))
        .arg(program)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    for (key, value) in env {
        match value {
            Some(value) => bounded.env(key, value),
            None => bounded.env_remove(key),
        };
    }
    if let Some(current_dir) = current_dir {
        bounded.current_dir(current_dir);
    }
    bounded
}

/// `kill -0` reports a zombie until an unrelated container PID 1 reaps it.
/// The provider contract is that descendants have exited, not that a runner's
/// init has already collected their status record.
fn process_running(pid: &str) -> bool {
    let numeric = pid.parse::<i32>().expect("numeric process pid");
    process_running_pid(numeric)
}

fn wait_for_pid(path: &Path, seconds: u64) -> Option<i32> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    loop {
        if let Ok(pid) = std::fs::read_to_string(path) {
            if let Some(pid) = pid.trim().parse::<i32>().ok().filter(|pid| *pid > 0) {
                return Some(pid);
            }
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Capture a fixture's identity, or confirm it already exited. A fast
/// provider can exit between writing its pidfile and our first identity
/// query; treating that gap as failure is a test race, not a product
/// regression. Returns `None` only when signal 0 reports `ESRCH` (no
/// process holds the pid, so ours definitively exited — pid reuse after
/// that cannot resurrect it). Zombies keep their identity queryable and
/// resolve to `Some`, like any live process.
fn wait_for_identity_or_exit(pid: i32, seconds: u64) -> Option<TestProcessIdentity> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    loop {
        if let Some(identity) = process_identity(pid) {
            return Some(identity);
        }
        // SAFETY: signal 0 only probes the fixture-owned PID.
        let probe = unsafe { libc::kill(pid, 0) };
        if probe != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return None;
        }
        if std::time::Instant::now() >= deadline {
            panic!("provider identity never observable for pid {pid}");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn wait_for_nonempty(path: &Path, seconds: u64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    loop {
        if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Wait until a fixture child reports a job-control stop. `SIGSTOP` is
/// asynchronous: `kill` returning does not mean the target stopped, and
/// releasing a fixture the moment `kill` returns lets Dot run a live
/// tick in the provider's write-then-exit window — acknowledging a
/// prompt the staged exit should have suppressed. `WUNTRACED` reports
/// the stop without consuming the eventual exit status, so the later
/// reap still observes the real outcome.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_for_stopped(pid: i32, seconds: u64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    loop {
        let mut status = 0;
        // SAFETY: pid is the fixture-owned Dot child.
        let observed = unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED | libc::WNOHANG) };
        if observed == pid {
            if libc::WIFSTOPPED(status) {
                return true;
            }
            // The child exited instead of stopping: it will never stage
            // the freeze, so report that rather than timing out.
            return false;
        }
        if observed < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn process_running_pid(pid: i32) -> bool {
    match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            let end = stat
                .windows(2)
                .rposition(|part| part == b") ")
                .expect("well-formed proc stat");
            stat.get(end + 2) != Some(&b'Z')
        }
        // A process reaped between the open and the read fails the read
        // with ESRCH rather than ENOENT; either way it is gone.
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => false,
        Err(error) => panic!("could not inspect process {pid}: {error}"),
    }
}

fn process_session(pid: i32) -> Option<i32> {
    // SAFETY: getsid observes only the positive fixture-owned PID.
    let session = unsafe { libc::getsid(pid) };
    (session > 0).then_some(session)
}

fn process_group(pid: i32) -> Option<i32> {
    // SAFETY: getpgid observes only the positive fixture-owned PID.
    let group = unsafe { libc::getpgid(pid) };
    (group > 0).then_some(group)
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
#[derive(Clone, Debug, Eq, PartialEq)]
struct TestProcessIdentity {
    pid: i32,
    group: i32,
    session: i32,
    generation: Vec<u8>,
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
fn process_identity(pid: i32) -> Option<TestProcessIdentity> {
    let generation = process_generation(pid)?;
    let identity = TestProcessIdentity {
        pid,
        group: process_group(pid)?,
        session: process_session(pid)?,
        generation,
    };
    (process_generation(pid)? == identity.generation).then_some(identity)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn process_generation(pid: i32) -> Option<Vec<u8>> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let end = stat.windows(2).rposition(|part| part == b") ")?;
    stat[end + 2..]
        .split(|byte| byte.is_ascii_whitespace())
        .nth(19)
        .map(<[u8]>::to_vec)
}

#[cfg(target_os = "macos")]
fn process_generation(pid: i32) -> Option<Vec<u8>> {
    let output = Command::new("/bin/ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let generation = output.status.success().then_some(output.stdout)?;
    (!generation.iter().all(u8::is_ascii_whitespace)).then_some(generation)
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
fn same_process(identity: &TestProcessIdentity) -> bool {
    process_identity(identity.pid).as_ref() == Some(identity)
}

struct PinnedTestProcess {
    identity: TestProcessIdentity,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pidfd: std::os::fd::OwnedFd,
}

impl PinnedTestProcess {
    fn claim(identity: TestProcessIdentity) -> Option<Self> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::fd::FromRawFd as _;

            // SAFETY: pidfd_open only observes the positive fixture PID.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, identity.pid, 0) };
            if fd < 0 {
                return None;
            }
            // SAFETY: a successful pidfd_open returns one newly owned fd.
            let pidfd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) };
            if !same_process(&identity) {
                return None;
            }
            Some(Self { identity, pidfd })
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            same_process(&identity).then_some(Self { identity })
        }
    }

    fn signal_for_cleanup(&self, signal: i32) -> bool {
        if !same_process(&self.identity) || self.identity.group == unsafe { libc::getpgrp() } {
            return false;
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::fd::AsRawFd as _;

            if self.identity.pid == self.identity.group {
                // The retained pidfd anchors this private group number across
                // validation and delivery, even if the leader exits.
                // SAFETY: the pinned fixture leader owns this process group.
                if unsafe { libc::kill(-self.identity.group, signal) } == 0 {
                    return true;
                }
            }
            // SAFETY: pidfd_send_signal targets the retained kernel identity.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.pidfd.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                ) == 0
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = signal;
            false
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
fn session_members(session: i32) -> Vec<TestProcessIdentity> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let pids = std::fs::read_dir("/proc")
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok()?.parse::<i32>().ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    #[cfg(target_os = "macos")]
    let pids = {
        Command::new("/bin/ps")
            .args(["-A", "-o", "pid="])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .filter_map(|pid| pid.parse::<i32>().ok())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    pids.into_iter()
        .filter_map(process_identity)
        .filter(|identity| identity.session == session)
        .collect()
}

/// Own a child placed in a private session so every failure path can stop
/// fixture processes without touching the test runner or an unrelated PID.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
struct TestSessionChild {
    child: Option<std::process::Child>,
    leader: TestProcessIdentity,
    foreground: Option<PinnedTestProcess>,
    reaped: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
impl TestSessionChild {
    fn new(child: std::process::Child) -> Self {
        let pid = child.id() as i32;
        // `spawn_test_session` and `spawn_on_pty` return only after their
        // pre-exec `setsid` succeeds, so these are stable fixture identities
        // even if the process exits before the first observation.
        Self {
            child: Some(child),
            leader: process_identity(pid).expect("observe private session leader"),
            foreground: None,
            reaped: false,
        }
    }

    fn id(&self) -> i32 {
        self.leader.pid
    }

    fn take_output_readers(&mut self) -> (std::process::ChildStdout, std::process::ChildStderr) {
        let child = self.child.as_mut().expect("retained test child");
        (
            child.stdout.take().expect("captured test stdout"),
            child.stderr.take().expect("captured test stderr"),
        )
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn observe_foreground(&mut self, identity: TestProcessIdentity) {
        self.foreground =
            Some(PinnedTestProcess::claim(identity).expect("pin foreground fixture identity"));
    }

    fn signal_leader_group(&self, signal: i32) -> std::io::Result<()> {
        let runner_group = unsafe { libc::getpgrp() };
        let identity = same_process(&self.leader)
            .then_some(&self.leader)
            .filter(|identity| identity.session == self.leader.session)
            .filter(|identity| identity.group != runner_group)
            .ok_or_else(|| std::io::Error::other("fixture process-group identity changed"))?;
        // SAFETY: the positive group was revalidated through its marked
        // member, belongs to this test-owned session, and is not the runner.
        if unsafe { libc::kill(-identity.group, signal) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn wait_bounded(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if child_exited_wnowait(self.child.as_ref().expect("retained test child"))
                .expect("inspect Dot exit status")
            {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn reap(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.as_mut().expect("retained test child").wait()?;
        self.reaped = true;
        Ok(status)
    }

    fn reap_with_output(&mut self) -> std::io::Result<std::process::Output> {
        let output = self
            .child
            .take()
            .expect("retained test child")
            .wait_with_output()?;
        self.reaped = true;
        Ok(output)
    }

    fn signal_session_members(&self, signal: i32) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            for identity in session_members(self.leader.session) {
                if identity.pid != std::process::id() as i32 {
                    if let Some(process) = PinnedTestProcess::claim(identity) {
                        let _ = process.signal_for_cleanup(signal);
                    }
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            // There is no portable stable handle for arbitrary descendants.
            // The retained leader group is handled separately; do not signal
            // a numeric member observed only through `ps`.
            let _ = signal;
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
fn child_exited_wnowait(child: &std::process::Child) -> std::io::Result<bool> {
    // SAFETY: waitid writes only the initialized local siginfo and WNOWAIT
    // preserves the child identity until fixture descendants are gone.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        if libc::waitid(
            libc::P_PID,
            child.id(),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(info.si_pid() != 0)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
impl Drop for TestSessionChild {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        if let Some(foreground) = &self.foreground {
            let _ = foreground.signal_for_cleanup(libc::SIGTERM);
        }
        let _ = self.signal_leader_group(libc::SIGTERM);
        self.signal_session_members(libc::SIGTERM);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            let child_done =
                child_exited_wnowait(self.child.as_ref().expect("retained test child"))
                    .unwrap_or(false);
            let members_done = session_members(self.leader.session)
                .into_iter()
                .filter(|identity| identity.pid != self.leader.pid)
                .all(|identity| !process_running_pid(identity.pid));
            if child_done && members_done {
                let _ = self.reap();
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        if let Some(foreground) = &self.foreground {
            let _ = foreground.signal_for_cleanup(libc::SIGKILL);
        }
        let _ = self.signal_leader_group(libc::SIGKILL);
        self.signal_session_members(libc::SIGKILL);
        let _ = self.child.as_mut().expect("retained test child").kill();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            let members_done = session_members(self.leader.session)
                .into_iter()
                .filter(|identity| identity.pid != self.leader.pid)
                .all(|identity| !process_running_pid(identity.pid));
            if child_exited_wnowait(self.child.as_ref().expect("retained test child"))
                .unwrap_or(false)
                && members_done
            {
                break;
            }
            self.signal_session_members(libc::SIGKILL);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if child_exited_wnowait(self.child.as_ref().expect("retained test child")).unwrap_or(false)
        {
            let _ = self.reap();
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
fn spawn_test_session(mut command: Command) -> TestSessionChild {
    use std::os::unix::process::CommandExt as _;

    // SAFETY: setsid is async-signal-safe and runs after fork before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    TestSessionChild::new(command.spawn().expect("guarded test command should start"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn spawn_on_pty(mut command: Command) -> (TestSessionChild, File) {
    use std::os::unix::process::CommandExt as _;

    let mut master_fd = -1;
    let mut slave_fd = -1;
    // SAFETY: openpty initializes both descriptors; the default terminal
    // attributes and window size are sufficient for this job-control test.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                // macOS takes *mut termios/*mut winsize while Linux takes
                // *const; null_mut() satisfies both through coercion.
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0,
        "openpty failed: {}",
        std::io::Error::last_os_error()
    );
    // openpty has no close-on-exec variant. Without the flag, a child that a
    // parallel test starts now inherits the slave, and the master reads no end
    // of file until that child exits.
    for fd in [master_fd, slave_fd] {
        // SAFETY: fcntl only sets a flag on these valid descriptors.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0,
            "set PTY close-on-exec failed"
        );
    }
    // SAFETY: openpty returned two newly owned descriptors above.
    let master = unsafe { File::from_raw_fd(master_fd) };
    // SAFETY: same ownership transfer for the slave descriptor.
    let slave = unsafe { File::from_raw_fd(slave_fd) };
    command
        .stdin(Stdio::from(
            slave.try_clone().expect("clone PTY slave stdin"),
        ))
        .stdout(Stdio::from(
            slave.try_clone().expect("clone PTY slave stdout"),
        ))
        .stderr(Stdio::from(
            slave.try_clone().expect("clone PTY slave stderr"),
        ));
    // SAFETY: after fork and before exec, create a private session and attach
    // descriptor zero's PTY as its controlling terminal.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = TestSessionChild::new(command.spawn().expect("PTY-backed Dot should start"));
    drop(slave);
    // SAFETY: F_GETFL/F_SETFL operate on this valid master descriptor.
    let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0, "read PTY flags failed");
    assert_eq!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0,
        "set PTY nonblocking failed"
    );
    (child, master)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_for_foreground(
    terminal: &File,
    pid: i32,
    session: i32,
    parent_group: i32,
    timeout: std::time::Duration,
) -> Option<TestProcessIdentity> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let identity = process_identity(pid);
        // SAFETY: tcgetpgrp only observes the valid PTY master descriptor.
        let terminal_group = unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) };
        if let Some(identity) = identity.filter(|identity| {
            identity.session == session
                && identity.group != parent_group
                && identity.group == terminal_group
        }) {
            return Some(identity);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_for_identity_exit(identity: &TestProcessIdentity, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while same_process(identity) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    !same_process(identity)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
/// Wait for a PTY-backed child while draining its master, returning the
/// collected output with whether the child exited in time.
///
/// BSD line disciplines block exit teardown until pending slave output
/// drains, so waiting on the child before first reading wedges the exit
/// on macOS (Linux discards instead). Drain concurrently instead.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_bounded_draining(
    child: &TestSessionChild,
    terminal: &mut File,
    timeout: std::time::Duration,
) -> (bool, Vec<u8>) {
    use std::io::Read as _;
    let deadline = std::time::Instant::now() + timeout;
    let mut output = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        match terminal.read(&mut chunk) {
            Ok(0) => {}
            Ok(count) => output.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.raw_os_error() == Some(libc::EIO) => {}
            Err(error) => panic!("read PTY master while waiting: {error}"),
        }
        if child.wait_bounded(std::time::Duration::from_millis(50)) {
            return (true, output);
        }
        if std::time::Instant::now() >= deadline {
            return (false, output);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_nonblocking_to_end(file: &mut File, timeout: std::time::Duration) -> Vec<u8> {
    let deadline = std::time::Instant::now() + timeout;
    let mut output = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => return output,
            Ok(count) => output.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    panic!("timed out waiting for fixture stream EOF; bytes={output:?}");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            // Linux PTY masters report EIO once the final slave closes.
            Err(error) if error.raw_os_error() == Some(libc::EIO) => return output,
            Err(error) => panic!("read fixture stream: {error}"),
        }
    }
}

fn ps_state_running(stdout: &[u8]) -> bool {
    match stdout
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
    {
        None | Some(b'Z') => false,
        Some(_) => true,
    }
}

struct EscapedProcess {
    process: PinnedTestProcess,
    active: bool,
}

impl EscapedProcess {
    fn new(pid: i32) -> Self {
        let identity = process_identity(pid).expect("observe escaped fixture identity");
        assert_eq!(identity.session, identity.pid, "escaped process session");
        assert_eq!(identity.group, identity.pid, "escaped process group");
        Self::from_identity(identity)
    }

    fn in_session(pid: i32, session: i32) -> Self {
        let identity = process_identity(pid).expect("observe fixture process identity");
        assert_eq!(identity.session, session, "fixture process session");
        Self::from_identity(identity)
    }

    fn from_identity(identity: TestProcessIdentity) -> Self {
        Self {
            process: PinnedTestProcess::claim(identity).expect("pin fixture process identity"),
            active: true,
        }
    }

    fn live_in_owned_session(&self) -> bool {
        same_process(&self.process.identity)
            && process_running_pid(self.process.identity.pid)
            && self.process.identity.group != unsafe { libc::getpgrp() }
    }

    fn observe_stopped(&mut self) -> bool {
        let stopped = !self.live_in_owned_session();
        if stopped {
            self.active = false;
        }
        stopped
    }

    fn stop(&mut self) -> bool {
        if self.live_in_owned_session() {
            let _ = self.process.signal_for_cleanup(libc::SIGKILL);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while same_process(&self.process.identity)
            && process_running_pid(self.process.identity.pid)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        self.observe_stopped()
    }
}

impl Drop for EscapedProcess {
    fn drop(&mut self) {
        if self.active {
            let _ = self.stop();
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn process_running_pid(pid: i32) -> bool {
    let output = Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|error| panic!("could not inspect process {pid}: {error}"));
    if output.status.success() {
        ps_state_running(&output.stdout)
    // SAFETY: a positive PID and signal zero only test existence.
    } else if unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        false
    } else {
        panic!(
            "ps could not inspect live process {pid}: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    }
}

fn assert_provider_signal(
    signal: i32,
    expected: i32,
) -> (TestProcessIdentity, TestProcessIdentity) {
    let fixture = Fixture::new("shdeps-provider-signal");
    let pid_file = fixture.home.join("provider-pid");
    let descendant_file = fixture.home.join("provider-descendant-pid");
    let signal_file = fixture.home.join("provider-signal");
    let merge_marker = fixture.home.join("merge-after-cancellation");
    let tmp = fixture.home.join("tmp");
    std::fs::create_dir(&tmp).expect("temporary directory");
    let extensions = fixture.home.join("extensions");
    let merge_hooks = extensions.join("merge-hooks.d");
    std::fs::create_dir_all(&merge_hooks).expect("merge hooks");
    std::fs::write(
        fixture.home.join(".config/dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndependency_provider=shdeps\nshdeps_update_policy=pinned\n",
    )
    .expect("signal config");
    std::fs::write(
        merge_hooks.join("10-later.sh"),
        b"merge() { printf ran >\"$HOME/merge-after-cancellation\"; }\n",
    )
    .expect("merge hook");
    std::fs::set_permissions(&extensions, std::fs::Permissions::from_mode(0o700))
        .expect("extensions mode");
    std::fs::set_permissions(&merge_hooks, std::fs::Permissions::from_mode(0o700))
        .expect("merge hooks mode");
    std::fs::set_permissions(
        merge_hooks.join("10-later.sh"),
        std::fs::Permissions::from_mode(0o644),
    )
    .expect("merge hook mode");
    let mut command = fixture.command();
    command
        .env("DOT_TEST_PROVIDER_HANG", "1")
        .env("DOT_TEST_PROVIDER_HANG_PID", &pid_file)
        .env("DOT_TEST_PROVIDER_HANG_DESCENDANT_PID", &descendant_file)
        .env("DOT_TEST_PROVIDER_SIGNAL_RECORD", &signal_file)
        .env("TMPDIR", &tmp);
    let mut child = spawn_test_session(command);
    let Some(provider_pid) = wait_for_pid(&pid_file, 15) else {
        panic!("provider did not publish its pid");
    };
    let provider_identity = process_identity(provider_pid).expect("observe provider identity");
    let provider_session = provider_identity.session;
    let mut provider = EscapedProcess::from_identity(provider_identity);
    let Some(descendant_pid) = wait_for_pid(&descendant_file, 15) else {
        panic!("provider did not publish its descendant pid");
    };
    let mut descendant = EscapedProcess::in_session(descendant_pid, provider_session);
    // The retained, unreaped child keeps this positive PID from being reused.
    assert_eq!(unsafe { libc::kill(child.id(), signal) }, 0);
    assert!(
        child.wait_bounded(std::time::Duration::from_secs(5)),
        "dot update did not finish after signal {signal}"
    );
    let cleanup_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while (!provider.observe_stopped() || !descendant.observe_stopped())
        && std::time::Instant::now() < cleanup_deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let provider_survived = !provider.observe_stopped();
    let descendant_survived = !descendant.observe_stopped();
    if provider_survived {
        provider.stop();
    }
    if descendant_survived {
        descendant.stop();
    }
    let output = child.reap_with_output().expect("dot output");
    assert_eq!(
        output.status.code(),
        Some(expected),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !provider_survived,
        "provider {provider_pid} survived cancellation"
    );
    assert!(
        !descendant_survived,
        "provider descendant {descendant_pid} survived cancellation"
    );
    assert_eq!(
        std::fs::read(&signal_file).expect("delivered signal marker"),
        b"TERM\n",
        "provider received the parent signal instead of cleanup TERM"
    );
    assert!(
        !merge_marker.exists(),
        "update started a merge hook after provider cancellation"
    );
    // Cancellation is not an outcome: an interrupted run leaves no last-run
    // stamp behind.
    assert!(
        !fixture.state.join("dot/update.last-run").exists(),
        "an interrupted update recorded a last-run outcome"
    );
    assert_eq!(
        std::fs::read_dir(&tmp)
            .expect("temporary directory")
            .count(),
        0,
        "provider cancellation left prompt or capture state"
    );
    assert!(
        !output
            .stdout
            .windows(b"[3/4] Configs".len())
            .any(|window| window == b"[3/4] Configs"),
        "update advanced to the merge stage after provider cancellation: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    (
        provider.process.identity.clone(),
        descendant.process.identity.clone(),
    )
}

#[test]
fn elapsed_times_of_any_width_normalize_alike() {
    for (row, want) in [
        (
            "[2/4] Tools      ok       done      7s\n",
            "[2/4] Tools      ok       done      Ns\n",
        ),
        (
            "[2/4] Tools      ok       done     12s\n",
            "[2/4] Tools      ok       done      Ns\n",
        ),
        (
            "[2/4] Tools      ok       done    123s\n",
            "[2/4] Tools      ok       done      Ns\n",
        ),
        ("Done in 153s.\n", "Done in Ns.\n"),
    ] {
        assert_eq!(
            String::from_utf8_lossy(&normalize_elapsed(row.as_bytes())),
            want
        );
    }
}

const CHANGED: &[u8] =
    b"[1/4] Overlays   running  checking overlay links                         Ns\n\
[1/4] Overlays   ok       0 overlays current                             Ns\n\
[2/4] Tools      running  checking configured dependencies               Ns\n\
[2/4] Tools      changed  1 changed                                      Ns\n\
\x20\x20changed  Cargo: 1 changed\n\
\x20\x20changed  ripgrep                      installed\n\
[3/4] Configs    running  checking config hooks                          Ns\n\
[3/4] Configs    ok       no config hooks                                Ns\n\
[4/4] Cleanup    running  normalizing worktree                           Ns\n\
[4/4] Cleanup    ok       no base repo                                   Ns\n\
Done in Ns. Reload your shell: source ~/.bashrc\n";

const UNAVAILABLE: &[u8] =
    b"[1/4] Overlays   running  checking overlay links                         Ns\n\
[1/4] Overlays   ok       0 overlays current                             Ns\n\
[2/4] Tools      running  checking configured dependencies               Ns\n\
[2/4] Tools      failed   shdeps unavailable; dependency install ski     Ns\n\
[3/4] Configs    running  checking config hooks                          Ns\n\
[3/4] Configs    ok       no config hooks                                Ns\n\
[4/4] Cleanup    running  normalizing worktree                           Ns\n\
[4/4] Cleanup    ok       no base repo                                   Ns\n\
Done with errors in Ns. Reload your shell: source ~/.bashrc\n";

const FAILED_UPDATE: &[u8] =
    b"[1/4] Overlays   running  checking overlay links                         Ns\n\
[1/4] Overlays   ok       0 overlays current                             Ns\n\
[2/4] Tools      running  checking configured dependencies               Ns\n\
[2/4] Tools      failed   1 failed                                       Ns\n\
\x20\x20failed   Cargo: 1 failed, 12ms\n\
\x20\x20failed   ripgrep                      network unavailable\n\
[3/4] Configs    running  checking config hooks                          Ns\n\
[3/4] Configs    ok       no config hooks                                Ns\n\
[4/4] Cleanup    running  normalizing worktree                           Ns\n\
[4/4] Cleanup    ok       no base repo                                   Ns\n\
Done with errors in Ns. Reload your shell: source ~/.bashrc\n";

const CHECKED: &[u8] =
    b"[1/4] Overlays   running  checking overlay links                         Ns\n\
[1/4] Overlays   ok       0 overlays current                             Ns\n\
[2/4] Tools      running  checking configured dependencies               Ns\n\
[2/4] Tools      ok       dependencies checked                           Ns\n\
[3/4] Configs    running  checking config hooks                          Ns\n\
[3/4] Configs    ok       no config hooks                                Ns\n\
[4/4] Cleanup    running  normalizing worktree                           Ns\n\
[4/4] Cleanup    ok       no base repo                                   Ns\n\
Done in Ns. Reload your shell: source ~/.bashrc\n";

fn assert_cli(output: &Output, status: i32, stdout: &[u8], stderr: &[u8]) {
    assert_eq!(
        output.status.code(),
        Some(status),
        "stdout={:?}\nstderr={:?}",
        output.stdout,
        output.stderr
    );
    assert_eq!(normalize_elapsed(&output.stdout), stdout);
    assert_eq!(output.stderr, stderr);
}

#[test]
fn bounded_output_reaps_a_timed_out_process_session() {
    let scratch = TempDir::new("shdeps-provider-timeout").expect("scratch");
    let script = scratch.path().join("hang");
    let leader = scratch.path().join("leader-pid");
    let descendant = scratch.path().join("descendant-pid");
    write_exec(
        &script,
        br#"#!/usr/bin/env bash
printf '%s\n' "$$" >"$LEADER_PID"
(sleep 30) &
printf '%s\n' "$!" >"$DESCENDANT_PID"
wait
"#,
    );
    let mut command = Command::new(&script);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("LEADER_PID", &leader)
        .env("DESCENDANT_PID", &descendant)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = bounded_output(command, 1);
    assert_eq!(
        output.status.code(),
        Some(124),
        "stderr={:?}",
        output.stderr
    );
    for pid_file in [&leader, &descendant] {
        let pid = std::fs::read_to_string(pid_file)
            .expect("timeout fixture pid")
            .trim()
            .to_string();
        assert!(!process_running(&pid), "timed-out process {pid} survived");
    }
}

#[test]
fn provider_conventional_signal_statuses_stop_the_update() {
    for (signal, code) in [
        (libc::SIGHUP, 129),
        (libc::SIGINT, 130),
        (libc::SIGQUIT, 131),
        (libc::SIGTERM, 143),
    ] {
        let fixture = Fixture::new(&format!("shdeps-provider-exit-{signal}"));
        let output = fixture
            .command()
            .env("DOT_TEST_PROVIDER_EXIT_CODE", code.to_string())
            .output()
            .expect("provider conventional signal exit");

        assert_eq!(
            output.status.code(),
            Some(code),
            "provider status {code} was not propagated: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output
                .stdout
                .windows(b"[3/4] Configs".len())
                .any(|window| window == b"[3/4] Configs"),
            "update continued after provider interruption {code}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            !output
                .stdout
                .windows(b"[4/4] Cleanup".len())
                .any(|window| window == b"[4/4] Cleanup"),
            "cleanup ran after provider interruption {code}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
extern "C" fn foreground_interrupt_exit(_signal: libc::c_int) {
    // SAFETY: _exit is async-signal-safe and preserves the conventional
    // provider cancellation status without running test-harness destructors.
    unsafe { libc::_exit(130) }
}

/// Helper mode for the composed PTY test below. The separate process takes a
/// real foreground-terminal lease while Dot remains in its original group.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn provider_foreground_interrupt_helper() {
    if std::env::var_os("DOT_TEST_PROVIDER_FOREGROUND_HELPER_MODE").is_none() {
        return;
    }

    // SAFETY: this helper is a dedicated process. It owns its process-group
    // transition and ignores SIGTTOU before changing the foreground lease.
    assert_eq!(
        unsafe { libc::setpgid(0, 0) },
        0,
        "set helper process group"
    );
    assert_ne!(
        unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) },
        libc::SIG_ERR,
        "ignore SIGTTOU"
    );
    let terminal = unsafe { libc::open(c"/dev/tty".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    assert!(
        terminal >= 0,
        "open controlling terminal: {}",
        std::io::Error::last_os_error()
    );
    let group = unsafe { libc::getpgrp() };
    assert_eq!(
        unsafe { libc::tcsetpgrp(terminal, group) },
        0,
        "give helper the foreground terminal: {}",
        std::io::Error::last_os_error()
    );
    assert_ne!(
        unsafe {
            libc::signal(
                libc::SIGINT,
                foreground_interrupt_exit as *const () as libc::sighandler_t,
            )
        },
        libc::SIG_ERR,
        "install SIGINT handler"
    );
    std::fs::write(
        std::env::var_os("DOT_TEST_PROVIDER_FOREGROUND_PID").expect("foreground helper pid marker"),
        format!("{}\n", std::process::id()),
    )
    .expect("publish foreground helper pid");

    loop {
        // SAFETY: pause has no pointer arguments; the SIGINT handler exits.
        unsafe { libc::pause() };
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn provider_foreground_interrupt_propagates_without_signaling_dot() {
    let fixture = Fixture::new("shdeps-provider-foreground-interrupt");
    let foreground_pid_file = fixture.home.join("provider-foreground-pid");
    let foreground_helper = std::env::current_exe().expect("provider foreground helper binary");
    let mut command = fixture.command();
    command
        .env("DOT_TEST_PROVIDER_FOREGROUND_INTERRUPT", "1")
        .env("DOT_TEST_PROVIDER_FOREGROUND_HELPER", foreground_helper)
        .env("DOT_TEST_PROVIDER_FOREGROUND_HELPER_MODE", "1")
        .env("DOT_TEST_PROVIDER_FOREGROUND_PID", &foreground_pid_file);
    let (mut dot, mut terminal) = spawn_on_pty(command);
    let dot_identity = process_identity(dot.id()).expect("observe PTY-backed Dot identity");
    assert_eq!(
        dot_identity, dot.leader,
        "Dot was not the leader of its private test session"
    );
    let foreground_pid = wait_for_pid(&foreground_pid_file, 10).expect("foreground provider pid");
    let foreground = wait_for_foreground(
        &terminal,
        foreground_pid,
        dot.leader.session,
        dot.leader.group,
        std::time::Duration::from_secs(10),
    )
    .expect("provider child did not own the terminal foreground group");
    dot.observe_foreground(foreground.clone());

    terminal
        .write_all(b"\x03")
        .expect("send the terminal VINTR character");
    let (exited, mut output) =
        wait_bounded_draining(&dot, &mut terminal, std::time::Duration::from_secs(10));
    assert!(
        exited,
        "Dot did not exit after the provider foreground interrupt"
    );
    output.extend_from_slice(&read_nonblocking_to_end(
        &mut terminal,
        std::time::Duration::from_secs(5),
    ));
    let foreground_gone = wait_for_identity_exit(&foreground, std::time::Duration::from_secs(5));
    let status = dot.reap().expect("reap PTY-backed Dot");

    assert_eq!(
        status.code(),
        Some(130),
        "foreground SIGINT was not propagated: {}",
        String::from_utf8_lossy(&output)
    );
    assert!(
        foreground_gone,
        "provider foreground child survived Dot's exit: {foreground:?}"
    );
    for phase in [b"[3/4] Configs".as_slice(), b"[4/4] Cleanup"] {
        assert!(
            !output.windows(phase.len()).any(|window| window == phase),
            "update advanced to {} after provider interruption: {}",
            String::from_utf8_lossy(phase),
            String::from_utf8_lossy(&output)
        );
    }
}

#[test]
fn provider_hup_cancellation_reaps_session() {
    let _ = assert_provider_signal(libc::SIGHUP, 129);
}

#[test]
fn provider_int_cancellation_reaps_session() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        const HELPER: &str = "DOT_TEST_PROVIDER_SUBREAPER_HELPER";
        if std::env::var_os(HELPER).is_none() {
            #[cfg(target_os = "linux")]
            let executable = PathBuf::from("/proc/self/exe");
            #[cfg(target_os = "android")]
            let executable =
                PathBuf::from(std::env::args_os().next().expect("test executable argv[0]"));
            let output = Command::new(executable)
                .args([
                    "--exact",
                    "provider_int_cancellation_reaps_session",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .output()
                .expect("subreaper test helper");
            assert!(
                output.status.success(),
                "subreaper helper failed with {:?}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // Keep any descendant Dot fails to reap parented to this helper so a
        // zombie cannot disappear into PID 1 and make the assertion vacuous.
        // SAFETY: PR_SET_CHILD_SUBREAPER accepts the integer enable flag.
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    }
    // Underscored: only the Linux/Android identity comparison below reads
    // the pair; every platform still runs the cancellation helper itself.
    let (_provider, _descendant) = assert_provider_signal(libc::SIGINT, 130);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let provider_exists = same_process(&_provider);
        let descendant_exists = same_process(&_descendant);
        for identity in [&_provider, &_descendant] {
            if same_process(identity) {
                // SAFETY: a matching generation is still an unreaped child of
                // this subreaper, so its positive PID cannot be recycled.
                unsafe { libc::waitpid(identity.pid, std::ptr::null_mut(), libc::WNOHANG) };
            }
        }
        assert!(!provider_exists, "provider was not reaped");
        assert!(!descendant_exists, "provider descendant was not reaped");
    }
}

#[test]
fn provider_quit_cancellation_reaps_session() {
    let _ = assert_provider_signal(libc::SIGQUIT, 131);
}

#[test]
fn provider_term_cancellation_reaps_session() {
    let _ = assert_provider_signal(libc::SIGTERM, 143);
}

#[test]
fn ps_state_requires_a_non_zombie_row() {
    for absent in [b"".as_slice(), b" \n".as_slice(), b"Z+\n".as_slice()] {
        assert!(!ps_state_running(absent), "state={absent:?}");
    }
    assert!(ps_state_running(b"S+\n"));
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
#[test]
fn provider_fixture_rejects_a_stale_process_generation() {
    let current = process_identity(std::process::id() as i32).expect("current process identity");
    let mut stale = current.clone();
    stale.generation.push(b'x');

    assert!(same_process(&current));
    assert!(!same_process(&stale));
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn provider_cleanup_handle_suppresses_reused_generation_delivery() {
    use std::os::unix::process::CommandExt as _;

    let mut command = Command::new("sleep");
    command.arg("30").stdin(Stdio::null());
    // SAFETY: setsid creates a private fixture session before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = command.spawn().expect("spawn cleanup fixture");
    let identity = process_identity(child.id() as i32).expect("fixture identity");
    let mut process = PinnedTestProcess::claim(identity).expect("pin fixture identity");
    process.identity.generation.push(b'x');

    assert!(!process.signal_for_cleanup(libc::SIGKILL));
    assert_eq!(child.try_wait().expect("observe fixture"), None);
    child.kill().expect("stop retained fixture child");
    child.wait().expect("reap retained fixture child");
}

fn assert_preparation_signal(stage: &str) {
    let rust = Fixture::new(&format!("shdeps-provider-signal-{stage}"));
    let helper = rust.signal_helper();
    let pid_file = rust.home.join("preparation-signal-pid");
    let leader_file = rust.home.join("preparation-signal-leader-pid");
    let signal_file = rust.home.join("preparation-signal-record");
    let signal_release = rust.home.join("preparation-signal-release");
    let curl_record = rust.home.join("preparation-curl-record");
    let merge_marker = rust.home.join("merge-after-preparation-cancellation");
    let tmp = rust.home.join("tmp");
    std::fs::create_dir(&tmp).expect("temporary directory");
    let extensions = rust.home.join("extensions");
    let merge_hooks = extensions.join("merge-hooks.d");
    std::fs::create_dir_all(&merge_hooks).expect("merge hooks");
    std::fs::write(
        rust.home.join(".config/dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndependency_provider=shdeps\nshdeps_update_policy=pinned\n",
    )
    .expect("signal config");
    std::fs::write(
        merge_hooks.join("10-later.sh"),
        b"merge() { printf ran >\"$HOME/merge-after-preparation-cancellation\"; }\n",
    )
    .expect("merge hook");
    std::fs::set_permissions(&extensions, std::fs::Permissions::from_mode(0o700))
        .expect("extensions mode");
    std::fs::set_permissions(&merge_hooks, std::fs::Permissions::from_mode(0o700))
        .expect("merge hooks mode");
    std::fs::set_permissions(
        merge_hooks.join("10-later.sh"),
        std::fs::Permissions::from_mode(0o644),
    )
    .expect("merge hook mode");
    let mut command = rust.command();
    command
        .env("TMPDIR", &tmp)
        .env("DOT_TEST_PROVIDER_SIGNAL_HELPER", &helper)
        .env("DOT_TEST_PROVIDER_SIGNAL_PID", &pid_file)
        .env("DOT_TEST_PROVIDER_SIGNAL_RECORD", &signal_file)
        .env("DOT_TEST_PROVIDER_SIGNAL_RELEASE", &signal_release)
        .env("DOT_TEST_PROVIDER_SIGNAL_LEADER_PID", &leader_file);
    match stage {
        "download" => {
            command
                .env_remove("SHDEPS_LIB")
                .env("SHDEPS_DIR", rust.home.join("missing-provider"))
                .env("SHDEPS_GIT_DEV_DIR", rust.home.join("missing-development"))
                .env("PATH", rust.signal_curl_path())
                .env("DOT_TEST_CURL_RECORD", &curl_record)
                .env("_DOT_SHDEPS_DOWNLOAD_RETRY_DELAY_SECONDS", "30");
        }
        "bootstrap" => {
            command
                .env("DOT_TEST_PROVIDER_SIGNAL_BOOTSTRAP", "1")
                .env("DOT_TEST_PROVIDER_BOOTSTRAP_DIAGNOSTIC", "1");
        }
        "abi" => {
            command.env("DOT_TEST_PROVIDER_SIGNAL_ABI", "1");
        }
        _ => panic!("unknown preparation stage"),
    }
    let mut child = spawn_test_session(command);
    let Some(pid) = wait_for_pid(&pid_file, 10) else {
        panic!("{stage} helper did not publish its pid");
    };
    let helper_identity = process_identity(pid).expect("observe preparation helper identity");
    let mut helper = EscapedProcess::from_identity(helper_identity);
    let leader_pid = wait_for_pid(&leader_file, if stage == "bootstrap" { 10 } else { 0 });
    if stage == "bootstrap" {
        assert!(
            leader_pid.is_some(),
            "bootstrap did not publish its supervised session leader"
        );
    }
    let mut leader = leader_pid
        .and_then(process_identity)
        .map(EscapedProcess::from_identity);
    std::fs::write(&signal_release, b"release\n").expect("release signal helper");
    let completed = child.wait_bounded(std::time::Duration::from_secs(5));
    let helper_survived = !helper.observe_stopped();
    let leader_survived = leader
        .as_mut()
        .is_some_and(|leader| !leader.observe_stopped());
    if helper_survived {
        helper.stop();
    }
    if leader_survived {
        leader.as_mut().expect("live preparation leader").stop();
    }
    assert!(completed, "Dot did not promptly cancel Shdeps {stage}");
    let output = child
        .reap_with_output()
        .expect("provider preparation output");

    assert!(
        !helper_survived,
        "Shdeps {stage} helper survived cancellation"
    );
    assert!(
        !leader_survived,
        "Shdeps {stage} session leader survived cancellation"
    );
    assert_eq!(
        output.status.code(),
        Some(130),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output
            .stdout
            .windows(b"checking overlay links".len())
            .any(|window| { window == b"checking overlay links" }),
        "completed pre-preparation output was lost on {stage} cancellation: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        !output
            .stdout
            .windows(b"checking configured dependencies".len())
            .any(|window| window == b"checking configured dependencies"),
        "Tools stage began before {stage} preparation completed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    if stage == "bootstrap" {
        assert!(
            output
                .stderr
                .windows(b"bootstrap diagnostic".len())
                .any(|window| window == b"bootstrap diagnostic"),
            "pre-signal bootstrap diagnostic was lost: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        std::fs::read(&signal_file).expect("preparation TERM marker"),
        format!("{}\n", libc::SIGTERM).as_bytes()
    );
    assert!(
        !rust.home.join("provider-record").exists(),
        "provider update ran after {stage} cancellation"
    );
    assert!(
        !merge_marker.exists(),
        "merge ran after {stage} cancellation"
    );
    for row in [b"[3/4] Configs".as_slice(), b"[4/4] Cleanup", b"Done "] {
        assert!(
            !output.stdout.windows(row.len()).any(|window| window == row),
            "update emitted a later row after {stage} cancellation: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    assert!(
        !rust.state.join("dot/update.lock.d").exists(),
        "update lock survived {stage} cancellation"
    );
    if stage == "abi" {
        assert!(
            !output
                .stderr
                .windows(b"timed out".len())
                .any(|window| window == b"timed out"),
            "ABI cancellation was misreported as timeout"
        );
    }
    if stage == "download" {
        assert_eq!(
            std::fs::read(&curl_record).expect("curl attempt record"),
            b"attempt\n",
            "download retried after cancellation"
        );
    }
    assert_eq!(
        std::fs::read_dir(&tmp)
            .expect("temporary directory")
            .count(),
        0,
        "Shdeps {stage} left temporary captures"
    );
}

#[test]
fn signal_cancels_provider_download() {
    assert_preparation_signal("download");
}

#[test]
fn signal_cancels_provider_bootstrap() {
    assert_preparation_signal("bootstrap");
}

#[test]
fn signal_cancels_provider_abi_probe() {
    assert_preparation_signal("abi");
}

#[test]
fn signal_cancels_provider_download_retry_delay() {
    let rust = Fixture::new("shdeps-provider-signal-download-delay");
    let curl_record = rust.home.join("download-delay-curl-record");
    let curl_pid_file = rust.home.join("download-delay-curl-pid");
    let tmp = rust.home.join("tmp");
    std::fs::create_dir(&tmp).expect("temporary directory");
    let mut command = rust.command();
    command
        .env("TMPDIR", &tmp)
        .env_remove("SHDEPS_LIB")
        .env("SHDEPS_DIR", rust.home.join("missing-provider"))
        .env("SHDEPS_GIT_DEV_DIR", rust.home.join("missing-development"))
        .env("PATH", rust.failing_curl_path())
        .env("DOT_TEST_CURL_RECORD", &curl_record)
        .env("DOT_TEST_CURL_PID", &curl_pid_file)
        .env("_DOT_SHDEPS_DOWNLOAD_RETRY_DELAY_SECONDS", "30");
    let mut child = spawn_test_session(command);
    let Some(curl_pid) = wait_for_pid(&curl_pid_file, 10) else {
        panic!("curl did not publish its pid");
    };
    let curl_identity = process_identity(curl_pid);
    let curl_exit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while curl_identity.as_ref().is_some_and(same_process)
        && std::time::Instant::now() < curl_exit_deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        !curl_identity.as_ref().is_some_and(same_process),
        "curl was still running before retry-delay cancellation"
    );
    assert!(
        wait_for_nonempty(&curl_record, 0),
        "curl did not record the first failed attempt"
    );
    // The retained, unreaped child keeps this positive PID from being reused.
    assert_eq!(unsafe { libc::kill(child.id(), libc::SIGINT) }, 0);
    let completed = child.wait_bounded(std::time::Duration::from_secs(5));

    assert!(
        completed,
        "Dot did not promptly cancel the download retry delay"
    );
    let output = child.reap_with_output().expect("download delay output");
    assert_eq!(
        output.status.code(),
        Some(130),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(&curl_record).expect("curl attempt record"),
        b"attempt\n",
        "download retried after retry-delay cancellation"
    );
    assert_eq!(
        std::fs::read_dir(&tmp)
            .expect("temporary directory")
            .count(),
        0,
        "download retry cancellation left its temporary installer"
    );
    assert!(
        !rust.state.join("dot/update.lock.d").exists(),
        "update lock survived download retry cancellation"
    );
}

#[test]
fn provider_download_combined_output_limit_is_bounded_and_aborts_update() {
    let rust = Fixture::new("shdeps-provider-download-output-budget");
    let curl_pid_file = rust.home.join("download-output-curl-pid");
    let stdout_path = rust.home.join("download-output-stdout");
    let output_path = rust.home.join("download-output-stderr");
    let stdout_file = std::fs::File::create(&stdout_path).expect("download stdout file");
    let output_file = std::fs::File::create(&output_path).expect("download stderr file");
    let mut command = rust.command();
    command
        .env_remove("SHDEPS_LIB")
        .env("SHDEPS_DIR", rust.home.join("missing-provider"))
        .env("SHDEPS_GIT_DEV_DIR", rust.home.join("missing-development"))
        .env("PATH", rust.adversarial_curl_path())
        .env("DOT_TEST_CURL_PID", &curl_pid_file)
        .env("DOT_TEST_CURL_MODE", "flood")
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(output_file));
    let mut child = spawn_test_session(command);
    let Some(curl_pid) = wait_for_pid(&curl_pid_file, 10) else {
        panic!("flooding curl did not publish its pid");
    };
    let mut curl = EscapedProcess::new(curl_pid);
    let started = std::time::Instant::now();
    let completed = child.wait_bounded(std::time::Duration::from_secs(8));
    if !completed {
        let _ = child.signal_leader_group(libc::SIGKILL);
        let _ = curl.stop();
    }
    let status = child.reap().expect("download overflow status");
    let stdout = std::fs::read(&stdout_path).expect("download stdout");
    let stderr = std::fs::read(&output_path).expect("download stderr");

    assert!(completed, "download output overflow was not bounded");
    assert_eq!(
        status.code(),
        Some(1),
        "unexpected download timeout status; stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(8));
    assert_eq!(
        stderr
            .windows(b"Shdeps provider output exceeded its safety limit".len())
            .filter(|window| *window == b"Shdeps provider output exceeded its safety limit")
            .count(),
        1,
        "download limit diagnostic was not stable: {}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(curl.observe_stopped(), "flooding curl survived teardown");
    assert!(
        !rust.home.join("provider-record").exists(),
        "provider ran after download overflow"
    );
    assert!(
        !stdout
            .windows(b"[3/4] Configs".len())
            .any(|window| window == b"[3/4] Configs"),
        "update advanced after download overflow"
    );
}

#[test]
fn provider_download_has_an_absolute_supervision_deadline() {
    let rust = Fixture::new("shdeps-provider-download-deadline");
    let curl_pid_file = rust.home.join("download-deadline-curl-pid");
    let stdout_path = rust.home.join("download-deadline-stdout");
    let output_path = rust.home.join("download-deadline-stderr");
    let stdout_file = std::fs::File::create(&stdout_path).expect("download stdout file");
    let output_file = std::fs::File::create(&output_path).expect("download stderr file");
    let mut command = rust.command();
    command
        .env_remove("SHDEPS_LIB")
        .env("SHDEPS_DIR", rust.home.join("missing-provider"))
        .env("SHDEPS_GIT_DEV_DIR", rust.home.join("missing-development"))
        .env("PATH", rust.adversarial_curl_path())
        .env("DOT_TEST_CURL_PID", &curl_pid_file)
        .env("DOT_TEST_CURL_MODE", "stall")
        .env("_DOT_SHDEPS_DOWNLOAD_TIMEOUT_SECONDS", "1")
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(output_file));
    let mut child = spawn_test_session(command);
    let Some(curl_pid) = wait_for_pid(&curl_pid_file, 10) else {
        panic!("stalled curl did not publish its pid");
    };
    let mut curl = EscapedProcess::new(curl_pid);
    let started = std::time::Instant::now();
    let completed = child.wait_bounded(std::time::Duration::from_secs(8));
    if !completed {
        let _ = child.signal_leader_group(libc::SIGKILL);
        let _ = curl.stop();
    }
    let status = child.reap().expect("download deadline status");
    let stdout = std::fs::read(&stdout_path).expect("download stdout");
    let stderr = std::fs::read(&output_path).expect("download stderr");

    assert!(completed, "download ignored its absolute deadline");
    assert_eq!(
        status.code(),
        Some(1),
        "unexpected backpressured download status; stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(8));
    assert!(curl.observe_stopped(), "stalled curl survived teardown");
    assert!(
        String::from_utf8_lossy(&stderr).contains("provider download timed out after 1s"),
        "missing stable timeout diagnostic: {}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(
        !rust.home.join("provider-record").exists(),
        "provider ran after download timeout"
    );
    assert!(
        !stdout
            .windows(b"[3/4] Configs".len())
            .any(|window| window == b"[3/4] Configs"),
        "update advanced after download timeout"
    );
}

#[test]
fn provider_download_deadline_interrupts_an_undrained_cli_pipe() {
    let rust = Fixture::new("shdeps-provider-download-pipe-deadline");
    let curl_pid_file = rust.home.join("download-pipe-curl-pid");
    let flood_ready = rust.home.join("download-pipe-flood-ready");
    let output_path = rust.home.join("download-pipe-stderr");
    let output_file = std::fs::File::create(&output_path).expect("download stderr file");
    let (reader, writer) = std::os::unix::net::UnixStream::pair().expect("blocked stdout pair");
    let mut command = rust.command();
    command
        .env_remove("SHDEPS_LIB")
        .env("SHDEPS_DIR", rust.home.join("missing-provider"))
        .env("SHDEPS_GIT_DEV_DIR", rust.home.join("missing-development"))
        .env("PATH", rust.adversarial_curl_path())
        .env("DOT_TEST_CURL_PID", &curl_pid_file)
        .env("DOT_TEST_CURL_MODE", "backpressure-timeout")
        .env("DOT_TEST_CURL_FLOOD_READY", &flood_ready)
        .env("_DOT_SHDEPS_DOWNLOAD_TIMEOUT_SECONDS", "3")
        .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
        .stderr(Stdio::from(output_file));
    let mut child = spawn_test_session(command);
    let Some(curl_pid) = wait_for_pid(&curl_pid_file, 10) else {
        panic!("backpressured curl did not publish its pid");
    };
    let mut curl = EscapedProcess::new(curl_pid);
    assert!(
        wait_for_nonempty(&flood_ready, 10),
        "curl did not finish publishing its bounded flood"
    );
    let queued_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut queued = 0;
    while std::time::Instant::now() < queued_deadline {
        // SAFETY: `reader` owns a connected Unix stream and FIONREAD writes
        // one initialized integer with its currently queued byte count.
        let result = unsafe { libc::ioctl(reader.as_raw_fd(), libc::FIONREAD, &mut queued) };
        assert_eq!(result, 0, "inspect blocked output pipe");
        if queued >= 4 * 1024 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        queued >= 4 * 1024,
        "Dot never filled the undrained output pipe (queued {queued} bytes)"
    );
    assert!(
        !child.wait_bounded(std::time::Duration::ZERO),
        "Dot exited before its undrained sink could exercise the deadline"
    );

    let started = std::time::Instant::now();
    let completed = child.wait_bounded(std::time::Duration::from_secs(6));
    if !completed {
        let _ = child.signal_leader_group(libc::SIGKILL);
        let _ = curl.stop();
    }
    let status = child.reap().expect("download pipe deadline status");
    drop(reader);
    let stderr = std::fs::read(&output_path).expect("download timeout stderr");

    assert!(
        completed,
        "download deadline was trapped behind an outward write for {:?}",
        started.elapsed()
    );
    assert_eq!(
        status.code(),
        Some(1),
        "unexpected backpressured download status; stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(6));
    assert!(
        curl.observe_stopped(),
        "backpressured curl survived teardown"
    );
    assert!(
        String::from_utf8_lossy(&stderr).contains("provider download timed out after 3s"),
        "missing stable timeout result: {}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(
        !rust.home.join("provider-record").exists(),
        "provider ran after the download timeout"
    );
}

#[test]
fn signal_during_completed_provider_teardown_stops_later_update_work() {
    let rust = Fixture::new("shdeps-provider-teardown-signal");
    let pid_file = rust.home.join("teardown-descendant-pid");
    let signal_file = rust.home.join("teardown-descendant-signal");
    let merge_marker = rust.home.join("merge-after-cancellation");
    let bootstrap_record = rust.home.join("bootstrap-record");
    let extensions = rust.home.join("extensions");
    let merge_hooks = extensions.join("merge-hooks.d");
    std::fs::create_dir_all(&merge_hooks).expect("merge hooks");
    std::fs::write(
        rust.home.join(".config/dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndependency_provider=shdeps\nshdeps_update_policy=pinned\n",
    )
    .expect("signal config");
    std::fs::write(
        merge_hooks.join("10-later.sh"),
        b"merge() { printf ran >\"$HOME/merge-after-cancellation\"; }\n",
    )
    .expect("merge hook");
    std::fs::set_permissions(&extensions, std::fs::Permissions::from_mode(0o700))
        .expect("extensions mode");
    std::fs::set_permissions(&merge_hooks, std::fs::Permissions::from_mode(0o700))
        .expect("merge hooks mode");
    std::fs::set_permissions(
        merge_hooks.join("10-later.sh"),
        std::fs::Permissions::from_mode(0o644),
    )
    .expect("merge hook mode");
    let before = git_head(&rust.root);
    let output = bounded_output(
        {
            let mut command = rust.command();
            command
                .env("DOT_TEST_PROVIDER_SIGNAL_DURING_TEARDOWN", "1")
                .env("DOT_TEST_PROVIDER_TEARDOWN_PID", &pid_file)
                .env("DOT_TEST_PROVIDER_TEARDOWN_SIGNAL", &signal_file)
                .env("DOT_TEST_PROVIDER_ADVANCE_SOURCE", "1")
                .env(
                    "DOT_TEST_PROVIDER_ADVANCED",
                    rust.home.join("provider-advanced"),
                )
                .env("DOT_TEST_PROVIDER_BOOTSTRAP_RECORD", &bootstrap_record);
            command
        },
        10,
    );
    let pid = wait_for_pid(&pid_file, 1).expect("teardown descendant pid");

    assert_eq!(
        output.status.code(),
        Some(130),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!process_running_pid(pid), "teardown descendant survived");
    assert_eq!(
        std::fs::read(&signal_file).expect("teardown TERM marker"),
        b"TERM\n"
    );
    assert_eq!(
        std::fs::read(&bootstrap_record).expect("bootstrap invocation record"),
        b"0 0\n",
        "provider re-executed after teardown latched SIGINT"
    );
    assert!(
        rust.home.join("provider-advanced").exists(),
        "provider did not reach its source-change boundary"
    );
    assert_ne!(
        before,
        git_head(&rust.root),
        "provider did not advance source"
    );
    assert!(
        !rust.state.join("dot/provider-reexec-failed").exists(),
        "provider cancellation created a re-exec checkpoint"
    );
    assert!(!merge_marker.exists(), "merge ran after teardown signal");
    for row in [b"[3/4] Configs".as_slice(), b"[4/4] Cleanup", b"Done "] {
        assert!(
            !output.stdout.windows(row.len()).any(|window| window == row),
            "update emitted a later row after teardown cancellation: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn elapsed_normalization_changes_only_ui_elapsed_positions() {
    let input = b"[1/4] Tools ok 2 current 10s\nDone in 2s\nDone with errors in 3s\nDone in 4s.\nDone with errors in 5s. Reload your shell: source ~/.bashrc\nDone in 6s. Reload your shell: source ~/.zshrc\n[hook diagnostic] 10s\n[one/4] malformed 8s\nretry after 10s\ncount=9s\xff\n";
    assert_eq!(
        normalize_elapsed(input),
        b"[1/4] Tools ok 2 current Ns\nDone in Ns\nDone with errors in Ns\nDone in Ns.\nDone with errors in Ns. Reload your shell: source ~/.bashrc\nDone in Ns. Reload your shell: source ~/.zshrc\n[hook diagnostic] 10s\n[one/4] malformed 8s\nretry after 10s\ncount=9s\xff\n"
    );
}

#[test]
fn explicit_reviewed_provider_runs_natively() {
    let rust = Fixture::new("shdeps-provider-explicit");
    // A process launched directly from the native executable does not inherit
    // Bash's shell-local BASH variable. With no strict DOT_BASH override, the
    // provider must resolve its retained bootstrap interpreter from PATH.
    let rust_output = rust
        .command()
        .env_remove("DOT_BASH")
        .env_remove("BASH")
        .output()
        .expect("run native provider without BASH");
    assert_cli(&rust_output, 0, CHANGED, b"");
    assert_eq!(
        std::fs::read(rust.home.join("provider-record")).expect("native provider record"),
        b"force=0 quiet=0 nested=1 jobs=2\n"
    );
}

#[test]
fn invalid_explicit_bash_reports_the_resolver_failure() {
    let rust = Fixture::new("shdeps-provider-invalid-bash");
    let missing = rust.home.join("missing/bash");
    let output = rust
        .command()
        .env("DOT_BASH", &missing)
        .output()
        .expect("run provider with invalid DOT_BASH");
    let expected = format!(
        "checkout Bash resolver: explicit interpreter is not Bash 4 or newer: {}\n",
        missing.display()
    );

    assert_cli(&output, 1, UNAVAILABLE, expected.as_bytes());
}

#[test]
fn invalid_explicit_bash_does_not_download_an_installer() {
    let rust = Fixture::new("shdeps-provider-invalid-bash-no-download");
    let missing_bash = rust.home.join("missing/bash");
    let missing_provider = rust.home.join("missing/provider");
    let curl_record = rust.home.join("curl-record");
    let output = rust
        .command()
        .env("DOT_BASH", &missing_bash)
        .env_remove("SHDEPS_LIB")
        .env("SHDEPS_DIR", &missing_provider)
        .env("PATH", rust.curl_path())
        .env("DOT_TEST_CURL_RECORD", &curl_record)
        .output()
        .expect("run provider with invalid DOT_BASH");
    let expected = format!(
        "checkout Bash resolver: explicit interpreter is not Bash 4 or newer: {}\n",
        missing_bash.display()
    );

    assert_cli(&output, 1, UNAVAILABLE, expected.as_bytes());
    assert!(
        !curl_record.exists(),
        "invalid Bash must fail before provider download"
    );
}

#[test]
fn closed_provider_path_contains_native_prerequisites_without_jq() {
    let rust = Fixture::new("shdeps-provider-closed-path");
    let path = PathBuf::from(rust.closed_tool_path());

    for name in ["bash", "git", "id", "mv"] {
        assert!(
            path.join(name).is_file(),
            "closed provider PATH omitted required {name}"
        );
    }
    assert!(
        path.join("sha256sum").is_file() || path.join("shasum").is_file(),
        "closed provider PATH omitted a supported hash command"
    );
    assert!(!path.join("jq").exists(), "closed provider PATH leaked jq");
}

#[test]
fn provider_processes_do_not_evaluate_bash_env() {
    let rust = Fixture::new("shdeps-provider-bash-env");
    let poison = rust.home.join("bash-env");
    let marker = rust.home.join("bash-env-ran");
    std::fs::write(&poison, format!("printf poison >>'{}'\n", marker.display()))
        .expect("BASH_ENV poison");

    let output = rust
        .command()
        .env("BASH_ENV", &poison)
        .env("PATH", rust.closed_tool_path())
        .output()
        .expect("run provider with BASH_ENV");

    assert_cli(&output, 0, CHANGED, b"");
    assert!(!marker.exists(), "provider process evaluated BASH_ENV");
}

#[test]
fn provider_processes_do_not_import_exported_functions() {
    let rust = Fixture::new("shdeps-provider-exported-function");
    let marker = rust.home.join("exported-function-ran");
    let function = format!(
        "() {{ builtin printf poison >>'{}'; builtin printf \"$@\"; }}",
        marker.display()
    );

    let output = rust
        .command()
        .env("BASH_FUNC_printf%%", function)
        .env("PATH", rust.closed_tool_path())
        .output()
        .expect("run provider with exported function");

    assert_cli(&output, 0, CHANGED, b"");
    assert!(!marker.exists(), "provider imported an exported function");
}

#[test]
fn bootstrap_selected_binary_is_the_only_executable_authority() {
    let rust = Fixture::new("shdeps-provider-selected-bin");
    let run = |fixture: &Fixture| {
        let alternate = fixture.home.join("provider-bin/shdeps");
        std::fs::create_dir_all(alternate.parent().expect("binary parent"))
            .expect("binary directory");
        write_exec(
            &alternate,
            format!(
                "#!/bin/sh\nDOT_TEST_BINARY_MARKER=selected exec {} \"$@\"\n",
                fixture.provider.join("shdeps").display()
            )
            .as_bytes(),
        );
        fixture
            .command()
            .env("DOT_TEST_BOOTSTRAP_BIN", &alternate)
            .env("DOT_TEST_RECORD_BINARY_MARKER", "1")
            .output()
            .expect("selected provider binary")
    };
    let rust_output = run(&rust);
    assert_cli(&rust_output, 0, CHANGED, b"");
    assert_eq!(
        std::fs::read(rust.home.join("provider-record")).expect("native binary marker"),
        b"force=0 quiet=0 nested=1 jobs=2\nbinary=selected\n"
    );

    let rust = Fixture::new("shdeps-provider-rejected-bin");
    let run = |fixture: &Fixture| {
        fixture
            .command()
            .env("DOT_TEST_BOOTSTRAP_BIN", "relative/shdeps")
            .output()
            .expect("rejected provider binary")
    };
    assert_cli(&run(&rust), 1, UNAVAILABLE, b"");
}

#[test]
fn missing_provider_uses_reviewed_download_natively() {
    let rust = Fixture::new("shdeps-provider-download");
    let run = |fixture: &Fixture| {
        let mut command = fixture.command();
        command
            .env_remove("SHDEPS_LIB")
            .env("SHDEPS_DIR", fixture.home.join("managed-shdeps"))
            .env("SHDEPS_GIT_DEV_DIR", fixture.home.join("missing-dev"))
            .env("PATH", fixture.curl_path())
            .env("DOT_TEST_CURL_RECORD", fixture.home.join("curl-record"));
        command.output().expect("download update")
    };
    let rust_output = run(&rust);
    assert_cli(&rust_output, 0, CHANGED, b"");
    assert_eq!(
        std::fs::read(rust.home.join("curl-record")).expect("native download record"),
        b"https://raw.githubusercontent.com/cgraf78/shdeps/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/install.sh\n"
    );
}

#[test]
fn provider_source_change_reexecs_once_natively() {
    let rust = Fixture::new("shdeps-provider-reexec");
    let run = |fixture: &Fixture| {
        fixture
            .command()
            .env("DOT_TEST_PROVIDER_ADVANCE_SOURCE", "1")
            .env(
                "DOT_TEST_PROVIDER_ADVANCED",
                fixture.home.join("provider-advanced"),
            )
            .output()
            .expect("reexec update")
    };
    let rust_output = run(&rust);
    let mut expected = b"[1/4] Overlays   running  checking overlay links                         Ns\n[1/4] Overlays   ok       0 overlays current                             Ns\n[2/4] Tools      running  checking configured dependencies               Ns\n[2/4] Tools      changed  1 changed                                      Ns\n  changed  Cargo: 1 changed\n  changed  ripgrep                      installed\n".to_vec();
    expected.extend_from_slice(CHANGED);
    assert_cli(&rust_output, 0, &expected, b"");
    assert!(rust.home.join("provider-advanced").exists());
    assert!(!rust.state.join("dot/provider-reexec-failed").exists());
}

#[test]
fn provider_abi_probe_obeys_its_deadline_natively() {
    let rust = Fixture::new("shdeps-provider-abi-timeout");
    let run = |fixture: &Fixture| {
        let started = std::time::Instant::now();
        let output = fixture
            .command()
            .env("DOT_TEST_PROVIDER_ABI_SLEEP", "1")
            // Keep the fixture's blocked child much longer than the generous
            // CI deadline, so this remains a no-hang assertion under load.
            .env("DOT_TEST_PROVIDER_ABI_SLEEP_SECONDS", "30")
            .env("_DOT_SHDEPS_ABI_TIMEOUT_SECONDS", "1")
            .output()
            .expect("timed ABI update");
        (output, started.elapsed())
    };
    let (rust_output, rust_elapsed) = run(&rust);
    assert!(
        rust_elapsed < std::time::Duration::from_secs(10),
        "native ABI probe ran for {rust_elapsed:?}"
    );
    assert_cli(
        &rust_output,
        1,
        UNAVAILABLE,
        b"  warning: Shdeps provider ABI probe timed out after 1s\n",
    );
}

#[test]
fn provider_capability_probe_obeys_its_deadline_natively() {
    let rust = Fixture::new("shdeps-provider-capability-timeout");
    let started = std::time::Instant::now();
    let output = rust
        .command()
        .env("DOT_TEST_PROVIDER_CAPABILITY_SLEEP", "1")
        .env("DOT_TEST_PROVIDER_CAPABILITY_SLEEP_SECONDS", "30")
        .env("_DOT_SHDEPS_ABI_TIMEOUT_SECONDS", "1")
        .output()
        .expect("timed capability update");

    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "native capability probe exceeded its bounded deadline"
    );
    assert_cli(
        &output,
        1,
        UNAVAILABLE,
        b"  warning: Shdeps provider capability probe timed out after 1s\n",
    );
}

#[test]
fn completed_abi_probe_cleans_inherited_stdout_descendants() {
    let rust = Fixture::new("shdeps-provider-abi-stdout-descendant");
    let pid_file = rust.home.join("abi-descendant-pid");
    let mut command = rust.command();
    command
        .env("DOT_TEST_PROVIDER_ABI_LEAK_STDOUT", "1")
        .env("DOT_TEST_PROVIDER_ABI_DESCENDANT_PID", &pid_file);
    let output = bounded_output(command, 10);
    assert_cli(&output, 0, CHANGED, b"");
    let pid = std::fs::read_to_string(pid_file)
        .expect("ABI descendant pid")
        .trim()
        .to_string();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while process_running(&pid) && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(
        !process_running(&pid),
        "ABI descendant {pid} remained running"
    );
}

#[test]
fn force_and_quiet_reach_the_provider_natively() {
    let rust = Fixture::new("shdeps-provider-flags");
    let run = |fixture: &Fixture| {
        fixture
            .command()
            .arg("--force")
            .arg("--quiet")
            .env("DOT_UPDATE_JOBS", "3")
            .env("DOT_TEST_PROVIDER_RECORD_PATH", "1")
            .env(
                "DOT_TEST_PROVIDER_BOOTSTRAP_RECORD",
                fixture.home.join("provider-bootstraps"),
            )
            .output()
            .expect("quiet forced update")
    };
    let rust_output = run(&rust);
    assert_cli(&rust_output, 0, b"", b"");
    // Force re-checks dependencies; it must not reach bootstrap, where
    // the installer would reinstall the healthy pinned provider tree.
    assert_eq!(
        std::fs::read(rust.home.join("provider-bootstraps")).expect("bootstrap record"),
        b"0 0\n"
    );
    assert_eq!(
        std::fs::read(rust.home.join("provider-record")).expect("native flags"),
        format!(
            "force=1 quiet=1 nested=1 jobs=3\npath={}\n",
            rust.home.join(".local/bin").display()
        )
        .as_bytes()
    );
}

#[test]
fn bootstrap_failure_retries_once_with_refresh() {
    let rust = Fixture::new("shdeps-provider-bootstrap-retry");
    let bootstraps = rust.home.join("provider-bootstraps");
    let output = rust
        .command()
        .arg("--force")
        .env("DOT_TEST_PROVIDER_BOOTSTRAP_FAIL_UNFORCED", "1")
        .env("DOT_TEST_PROVIDER_BOOTSTRAP_RECORD", &bootstraps)
        .env("SHDEPS_BOOTSTRAP_FORCE", "1")
        .output()
        .expect("bootstrap retry update");
    assert_cli(&output, 0, CHANGED, b"");
    assert_eq!(
        std::fs::read(&bootstraps).expect("bootstrap record"),
        b"0 0\n0 1\n",
        "ambient bootstrap force must be scrubbed, retry must refresh once"
    );
}

#[test]
fn latest_policy_checks_via_provider_not_bootstrap_reinstall() {
    let rust = Fixture::new("shdeps-provider-latest-ttl");
    let bootstraps = rust.home.join("provider-bootstraps");
    let output = rust
        .command()
        .env("DOT_SHDEPS_UPDATE_POLICY", "latest")
        .env("DOT_TEST_PROVIDER_BOOTSTRAP_RECORD", &bootstraps)
        .env("DOT_TEST_PROVIDER_RECORD_TTL", "1")
        .output()
        .expect("latest update");
    assert_cli(&output, 0, CHANGED, b"");
    assert_eq!(
        std::fs::read(&bootstraps).expect("bootstrap record"),
        b"0 0\n",
        "latest must not force a bootstrap reinstall"
    );
    assert!(
        std::fs::read(rust.home.join("provider-record"))
            .expect("provider record")
            .ends_with(b"ttl=0\n"),
        "latest must zero the provider self-update TTL"
    );
}

#[test]
fn bootstrap_terminal_status_is_not_retried() {
    let rust = Fixture::new("shdeps-provider-bootstrap-terminal");
    let bootstraps = rust.home.join("provider-bootstraps");
    let output = rust
        .command()
        .env("DOT_TEST_PROVIDER_BOOTSTRAP_FAIL", "1")
        .env("DOT_TEST_PROVIDER_BOOTSTRAP_FAIL_CODE", "125")
        .env("DOT_TEST_PROVIDER_BOOTSTRAP_RECORD", &bootstraps)
        .output()
        .expect("terminal bootstrap update");
    assert!(!output.status.success());
    assert_eq!(
        std::fs::read(&bootstraps).expect("bootstrap record"),
        b"0 0\n",
        "retained-recovery status must not retry forced"
    );
}

#[test]
fn failed_provider_update_keeps_actionable_output_natively() {
    let rust = Fixture::new("shdeps-provider-failure");
    let run = |fixture: &Fixture| {
        fixture
            .command()
            .env("DOT_TEST_PROVIDER_FAIL", "1")
            .output()
            .expect("failed provider update")
    };
    let rust_output = run(&rust);
    assert_cli(&rust_output, 1, FAILED_UPDATE, b"");
}

#[test]
fn second_provider_source_change_publishes_checkpoint_natively() {
    let rust = Fixture::new("shdeps-provider-checkpoint");
    let run = |fixture: &Fixture| {
        fixture
            .command()
            .env("DOT_TEST_PROVIDER_ADVANCE_TWICE", "1")
            .env(
                "DOT_TEST_PROVIDER_ADVANCED",
                fixture.home.join("provider-advanced"),
            )
            .output()
            .expect("double-change update")
    };
    let rust_output = run(&rust);
    let expected = b"[1/4] Overlays   running  checking overlay links                         Ns\n[1/4] Overlays   ok       0 overlays current                             Ns\n[2/4] Tools      running  checking configured dependencies               Ns\n[2/4] Tools      changed  1 changed                                      Ns\n  changed  Cargo: 1 changed\n  changed  ripgrep                      installed\n[1/4] Overlays   running  checking overlay links                         Ns\n[1/4] Overlays   ok       0 overlays current                             Ns\n[2/4] Tools      running  checking configured dependencies               Ns\n[2/4] Tools      changed  1 changed                                      Ns\n  changed  Cargo: 1 changed\n  changed  ripgrep                      installed\nDone with errors in Ns. Reload your shell: source ~/.bashrc\n";
    assert_cli(
        &rust_output,
        1,
        expected,
        b"  warning: dot changed twice during one update; rerun to validate the provider checkpoint\n",
    );
    let rust_checkpoint = rust.state.join("dot/provider-reexec-failed");
    let body = std::fs::read_to_string(&rust_checkpoint).expect("checkpoint");
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], "cgraf78 dot provider reexec checkpoint v1");
    let before = lines[1].strip_prefix("before=").expect("before field");
    let after = lines[2].strip_prefix("after=").expect("after field");
    assert!(dot::shdeps::revision_valid(before));
    assert!(dot::shdeps::revision_valid(after));
    assert_ne!(before, after);
    assert_eq!(
        std::fs::metadata(rust_checkpoint)
            .expect("checkpoint metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

/// Each provider `update` run's parent Dot process as `(pid, argv)`, in
/// order: the process that drove each Tools stage.
fn provider_parents(fixture: &Fixture) -> Vec<(String, String)> {
    std::fs::read_to_string(fixture.home.join("provider-parents"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let (pid, args) = line.split_once('|').expect("parent record");
            (pid.to_string(), args.trim().to_string())
        })
        .collect()
}

/// An update of a release-installed Dot whose Tools stage swaps in the
/// staged `releases` (colon-separated, first existing wins per run). The
/// outer process runs under a distinctive `argv[0]`, so the provider's
/// parent record tells the original image from the exec'd new binary.
fn release_update(fixture: &Fixture, releases: &[&Path]) -> Command {
    use std::os::unix::process::CommandExt as _;

    let mut command = fixture.command();
    let joined = std::env::join_paths(releases).expect("release list");
    command
        .arg0("dot-before-handoff")
        .env("DOT_TEST_PROVIDER_RELEASES", joined)
        .env(
            "DOT_TEST_PROVIDER_PARENT_RECORD",
            fixture.home.join("provider-parents"),
        );
    command
}

/// Merge hook recording whether it saw the update lock claim and the
/// handoff markers (`token|once|expected`); hooks get only the claim.
const TOKEN_HOOK: &[u8] = b"merge() { printf '%s|%s|%s\\n' \"${DOT_UPDATE_LOCK_TOKEN:+set}\" \"${DOT_REEXEC_ONCE:-unset}\" \"${DOT_REEXEC_EXPECTED_REVISION:-unset}\" >>\"$HOME/hook-token\"; }\n";

#[test]
fn release_upgrade_hands_off_to_the_new_binary() {
    // A release install has no `.git`: the upgrade is visible only in its
    // install metadata. The rest of the run must execute the new binary,
    // in the same process (so it re-enters the held update lock).
    let fixture = Fixture::release("shdeps-release-handoff");
    fixture.with_merge_hook(TOKEN_HOOK);
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let output = release_update(&fixture, &[&next])
        .output()
        .expect("release handoff update");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stderr, b"", "{output:?}");
    let parents = provider_parents(&fixture);
    assert_eq!(parents.len(), 2, "{parents:?}");
    assert_eq!(parents[0].0, parents[1].0, "the handoff kept the process");
    assert_eq!(parents[0].1, "dot-before-handoff update");
    assert_eq!(
        parents[1].1,
        format!("{} update", fixture.root.join("dot").display()),
        "the continuation runs the new release binary"
    );
    // Config hooks run only in the continuation, under the carried claim.
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("hook-token")).expect("hook record"),
        "set|unset|unset\n"
    );
    let stdout = String::from_utf8_lossy(&normalize_elapsed(&output.stdout)).into_owned();
    assert_eq!(
        stdout.matches("[2/4] Tools      changed").count(),
        2,
        "{stdout}"
    );
    assert_eq!(stdout.matches("Done in Ns.").count(), 1, "{stdout}");
    // The continuation announces itself before its stage counter restarts.
    let announced = format!(
        "  continuing with dot {}\n[1/4]",
        &dot::version::COMMIT[..12]
    );
    assert_eq!(stdout.matches(&announced).count(), 1, "{stdout}");
    assert!(
        !fixture.state.join("dot/update.lock.d").exists(),
        "the continuation released the update lock"
    );
    assert!(!fixture.state.join("dot/provider-reexec-failed").exists());
}

#[test]
fn release_handoff_preserves_flags_and_records_one_cron_outcome() {
    let fixture = Fixture::release("shdeps-release-handoff-cron");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let output = release_update(&fixture, &[&next])
        .args(["--cron", "-f"])
        .output()
        .expect("cron release handoff update");
    assert_cli(&output, 0, b"", b"");
    let parents = provider_parents(&fixture);
    assert_eq!(parents.len(), 2, "{parents:?}");
    assert_eq!(
        parents[1].1,
        format!("{} update --cron -f", fixture.root.join("dot").display())
    );
    // The provider record is rewritten by each Tools run: this is the
    // continuation's view of the flags.
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("provider-record")).expect("flags"),
        "force=1 quiet=1 nested=1 jobs=2\n"
    );
    // One cron invocation, one outcome: the exec'd continuation's.
    let log = std::fs::read_to_string(dot::update_status::update_log_path(&fixture.state))
        .expect("cron outcome log");
    let outcomes: Vec<Vec<&str>> = log
        .lines()
        .map(|line| line.split(' ').skip(1).collect())
        .collect();
    assert_eq!(outcomes, [["ok", "update"]], "{log}");
}

#[test]
fn release_handoff_falls_back_when_the_new_binary_fails_its_guard() {
    // Metadata that does not match the binary it ships (a broken release,
    // or a downgrade to a Dot without release-aware guards) must not stop
    // the update: the running Dot finishes it and says why.
    let fixture = Fixture::release("shdeps-release-handoff-mismatch");
    fixture.with_merge_hook(TOKEN_HOOK);
    let mismatched = "2222222222222222222222222222222222222222";
    let next = fixture.stage_release("next-release", mismatched, true);
    let output = release_update(&fixture, &[&next])
        .output()
        .expect("release update with a mismatched binary");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "  warning: dot 222222222222 was installed but its binary did not pass its startup check (dot: re-exec revision mismatch: expected {mismatched}, found <missing>); finishing this update on the running dot\n"
        )
    );
    assert_eq!(provider_parents(&fixture).len(), 1);
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("hook-token")).expect("hook record"),
        "set|unset|unset\n"
    );
    assert!(!fixture.state.join("dot/update.lock.d").exists());
}

#[test]
fn release_handoff_falls_back_when_the_new_binary_is_missing() {
    let fixture = Fixture::release("shdeps-release-handoff-missing");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, false);
    let output = release_update(&fixture, &[&next])
        .output()
        .expect("release update without its binary");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let short = &dot::version::COMMIT[..12];
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "  warning: dot {short} was installed but its binary is missing; finishing this update on the running dot\n"
        )
    );
    assert_eq!(provider_parents(&fixture).len(), 1);
    assert!(!fixture.state.join("dot/update.lock.d").exists());
}

#[test]
fn second_release_change_publishes_a_checkpoint_the_next_run_consumes() {
    // The continuation's own Tools stage installs yet another release: the
    // generation guard stops there instead of handing off again, and the
    // next run validates the checkpoint against the installed metadata.
    let fixture = Fixture::release("shdeps-release-handoff-twice");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let third_commit = "3333333333333333333333333333333333333333";
    let third = fixture.stage_release("third-release", third_commit, true);
    let output = release_update(&fixture, &[&next, &third])
        .output()
        .expect("double release change");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        output.stderr,
        b"  warning: dot changed twice during one update; rerun to validate the provider checkpoint\n"
    );
    assert_eq!(provider_parents(&fixture).len(), 2);
    let checkpoint = fixture.state.join("dot/provider-reexec-failed");
    let body = std::fs::read_to_string(&checkpoint).expect("checkpoint");
    assert_eq!(
        body,
        format!(
            "cgraf78 dot provider reexec checkpoint v1\nbefore={}\nafter={third_commit}\n",
            dot::version::COMMIT
        )
    );
    assert!(!fixture.state.join("dot/update.lock.d").exists());

    let rerun = fixture.command().output().expect("rerun after checkpoint");
    assert_cli(&rerun, 0, CHANGED, b"");
    assert!(!checkpoint.exists(), "the rerun consumed the checkpoint");
}

#[test]
fn release_continuation_children_inherit_only_the_process_environment() {
    // The continuation's process environment carries the handoff contract,
    // but providers must see what a plain run gives them: no lock claim and
    // no flag exports (`-v` exports `SHDEPS_LOG_LEVEL` only to Dot's own
    // command environment).
    let fixture = Fixture::release("shdeps-release-handoff-env");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let record = fixture.home.join("provider-env");
    let output = release_update(&fixture, &[&next])
        .arg("-v")
        .env("DOT_TEST_PROVIDER_ENV_RECORD", &record)
        .output()
        .expect("verbose release handoff update");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(provider_parents(&fixture).len(), 2);
    assert_eq!(
        std::fs::read_to_string(&record).expect("provider env record"),
        "token= log=unset once=unset expected=unset started=unset\n".repeat(2)
    );
}

#[test]
fn release_handoff_prunes_once_without_leaking_the_policy() {
    let fixture = Fixture::release("shdeps-release-handoff-prune");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let output = release_update(&fixture, &[&next])
        .env("DOT_SHDEPS_PRUNE", "always")
        .output()
        .expect("pruning release handoff update");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(provider_parents(&fixture).len(), 2);
    let stdout = String::from_utf8_lossy(&normalize_elapsed(&output.stdout)).into_owned();
    assert_eq!(stdout.matches("Prune      ok").count(), 1, "{stdout}");
    assert_eq!(
        prune_record(&fixture),
        Some(expected_prune_record(&fixture, false))
    );
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("prune-record.update-env"))
            .expect("provider update env record"),
        "unset\n"
    );
}

#[test]
fn release_handoff_keeps_the_prune_default_under_cron() {
    // The continuation re-reads the policy from the environment it is
    // handed: an unset policy must stay unset there (so the default cron
    // prune runs once, in the continuation), and an explicit `never` or a
    // typo must reach it (so neither turns into the default after the
    // exec). The typo warns once across both halves.
    let typo = "  warning: ignoring DOT_SHDEPS_PRUNE=weekly; expected never, cron, or always\n";
    for (mode, expect_prune, stderr) in [
        (None, true, ""),
        (Some("never"), false, ""),
        (Some("weekly"), false, typo),
    ] {
        let fixture = Fixture::release("shdeps-release-handoff-default-prune");
        let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
        let mut command = release_update(&fixture, &[&next]);
        command.arg("--cron");
        if let Some(mode) = mode {
            command.env("DOT_SHDEPS_PRUNE", mode);
        }
        let output = command.output().expect("cron release handoff update");
        assert_eq!(output.status.code(), Some(0), "{mode:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{mode:?}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            stderr,
            "{mode:?}: {output:?}"
        );
        assert_eq!(provider_parents(&fixture).len(), 2, "{mode:?}");
        assert_eq!(
            prune_record(&fixture),
            expect_prune.then(|| expected_prune_record(&fixture, true)),
            "mode {mode:?}"
        );
    }
}

#[test]
fn release_handoff_reports_unknown_config_keys_once() {
    // The first half hands the lines it printed to the continuation, which
    // skips exactly those: the boundary key and the invalid prune policy do
    // not repeat, while a key that only appeared during the first half's
    // Tools stage is still reported by the continuation's boundary.
    let fixture = Fixture::release("shdeps-release-handoff-unknown-key");
    std::fs::write(
        fixture.home.join(".config/dot/config"),
        b"version=1\ndependency_provider=shdeps\nshdeps_update_policy=pinned\nfuture_feature=1\n",
    )
    .expect("config with a future key");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let output = release_update(&fixture, &[&next])
        .env("DOT_SHDEPS_PRUNE", "weekly")
        .env("DOT_TEST_PROVIDER_APPEND_CONFIG", "arrived_midway=1")
        .output()
        .expect("release handoff update with unknown keys");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(provider_parents(&fixture).len(), 2);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "dot: config: warning: unknown key 'future_feature' ignored (newer dot?)\n",
            "  warning: ignoring DOT_SHDEPS_PRUNE=weekly; expected never, cron, or always\n",
            "dot: config: warning: unknown key 'arrived_midway' ignored (newer dot?)\n",
        )
    );
}

#[test]
fn release_upgrade_hands_off_even_when_another_dependency_failed() {
    // Shdeps swaps the release root atomically, so a changed root is a whole
    // new release even when some other dependency failed in the same run.
    let fixture = Fixture::release("shdeps-release-handoff-tools-failure");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let output = release_update(&fixture, &[&next])
        .env("DOT_TEST_PROVIDER_FAIL", "1")
        .output()
        .expect("release handoff after a failed dependency");
    // The continuation's own Tools run fails the same way.
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let parents = provider_parents(&fixture);
    assert_eq!(parents.len(), 2, "{parents:?}");
    assert_eq!(
        parents[1].1,
        format!("{} update", fixture.root.join("dot").display())
    );
}

#[test]
fn release_whose_metadata_vanished_finishes_in_place() {
    // The provider left the release root without readable metadata: the
    // upgrade cannot be identified, which must not fail an update that
    // releases always finished in place before.
    let fixture = Fixture::release("shdeps-release-metadata-gone");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    std::fs::remove_file(next.join(".dot-install.json")).expect("drop staged metadata");
    let output = release_update(&fixture, &[&next])
        .output()
        .expect("release update losing its metadata");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        output.stderr,
        b"  warning: dot changed during the update but its release metadata is unreadable; finishing this update on the running dot\n"
    );
    assert_eq!(provider_parents(&fixture).len(), 1);
}

#[test]
fn release_exec_failure_after_the_probe_records_a_failed_run() {
    // The new binary passes its probe and then disappears before the exec
    // (a racing reinstall): the run fails visibly, records its cron outcome,
    // and releases the update lock for the next run.
    let fixture = Fixture::release("shdeps-release-handoff-exec-failure");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, false);
    write_exec(&next.join("dot"), b"#!/bin/sh\nrm -f \"$0\"\nexit 0\n");
    let output = release_update(&fixture, &[&next])
        .arg("--cron")
        .output()
        .expect("release handoff whose exec fails");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(output.stdout, b"");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "dot: cannot start the updated dot at {}: No such file or directory (os error 2); rerun `dot update` to finish\n",
            fixture.root.join("dot").display()
        )
    );
    assert_eq!(
        last_cron_outcome(&fixture),
        ["fail", "update", "update:dot"]
    );
    let log = std::fs::read_to_string(dot::update_status::update_log_path(&fixture.state))
        .expect("cron outcome log");
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(!fixture.state.join("dot/update.lock.d").exists());
}

#[test]
fn release_continuation_reenters_the_held_lock() {
    // The lock is held across the exec, never released and retaken, so no
    // other update can run between the halves: both Tools runs see the very
    // same owner record (pid, start, and token).
    let fixture = Fixture::release("shdeps-release-handoff-lock-identity");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let record = fixture.home.join("lock-record");
    let output = release_update(&fixture, &[&next])
        .env(
            "DOT_TEST_PROVIDER_LOCK_OWNER",
            dot::update_lock::lock_path(&fixture.state).join("owner"),
        )
        .env("DOT_TEST_PROVIDER_LOCK_RECORD", &record)
        .output()
        .expect("release handoff update");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let body = std::fs::read_to_string(&record).expect("lock record");
    let halves: Vec<&str> = body.split("--\n").filter(|half| !half.is_empty()).collect();
    assert_eq!(halves.len(), 2, "{body}");
    assert!(halves[0].contains("token\t"), "{body}");
    assert_eq!(halves[0], halves[1], "the continuation took a fresh lock");
}

#[test]
fn release_continuation_that_cannot_reenter_the_lock_records_a_failed_run() {
    // Something replaced the lock's claim during the first half: the
    // continuation cannot re-enter and stops before its engine, but the cron
    // run still gets its one outcome line.
    let fixture = Fixture::release("shdeps-release-handoff-lock-stolen");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let output = release_update(&fixture, &[&next])
        .arg("--cron")
        .env(
            "DOT_TEST_PROVIDER_STEAL_LOCK",
            dot::update_lock::lock_path(&fixture.state).join("owner"),
        )
        .output()
        .expect("release handoff with a stolen lock");
    assert_cli(&output, 75, b"", b"");
    assert_eq!(provider_parents(&fixture).len(), 1);
    let log = std::fs::read_to_string(dot::update_status::update_log_path(&fixture.state))
        .expect("cron outcome log");
    assert_eq!(log.lines().count(), 1, "{log}");
    assert_eq!(
        last_cron_outcome(&fixture),
        ["fail", "update", "update:dot"]
    );
}

#[test]
fn release_continuation_stays_cancellable() {
    // The exec'd image must start with the handled signals unblocked, or
    // SIGTERM would sit pending for the rest of the continuation.
    let fixture = Fixture::release("shdeps-release-handoff-sigterm");
    fixture.with_merge_hook(b"merge() { : >\"$HOME/hook-started\"; sleep 30; }\n");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let mut command = release_update(&fixture, &[&next]);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = command.spawn().expect("spawn release handoff");
    let started = fixture.home.join("hook-started");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !started.exists() {
        if std::time::Instant::now() >= deadline || child.try_wait().expect("poll").is_some() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the continuation's config hook never started");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        provider_parents(&fixture).len(),
        2,
        "the hook runs in the continuation"
    );
    // SAFETY: signals our own child, which is not yet reaped.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let sent = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll") {
            break Some(status);
        }
        if sent.elapsed() > std::time::Duration::from_secs(10) {
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert_eq!(
        status.and_then(|status| status.code()),
        Some(143),
        "the continuation ignored SIGTERM"
    );
}

#[test]
fn release_handoff_probe_obeys_its_deadline() {
    // A new binary that hangs on startup must not hang the update: the probe
    // is bounded and the running Dot finishes the run.
    let fixture = Fixture::release("shdeps-release-handoff-probe-hang");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, false);
    write_exec(
        &next.join("dot"),
        b"#!/bin/sh\nprintf '%s\\n' \"$$\" >\"$HOME/probe-pid\"\nexec sleep 30\n",
    );
    let started = std::time::Instant::now();
    let output = release_update(&fixture, &[&next])
        .env("_DOT_REEXEC_PROBE_TIMEOUT_SECONDS", "1")
        .output()
        .expect("release update with a hanging binary");
    // Well under the 10 s default, so an ignored knob fails here.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(8),
        "the probe ran for {:?}",
        started.elapsed()
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let short = &dot::version::COMMIT[..12];
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "  warning: dot {short} was installed but its binary did not pass its startup check; finishing this update on the running dot\n"
        )
    );
    assert_eq!(provider_parents(&fixture).len(), 1);
    let pid = std::fs::read_to_string(fixture.home.join("probe-pid"))
        .expect("probe pid")
        .trim()
        .to_string();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while process_running(&pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!process_running(&pid), "the hung probe {pid} survived");
}

#[test]
fn release_reached_through_a_launcher_symlink_hands_off() {
    // Hosts run `~/.local/bin/dot`, a symlink into the release root. The
    // runtime resolves the physical root, so detection and the exec target
    // follow the release, not the link.
    let fixture = Fixture::release("shdeps-release-handoff-symlink");
    let next = fixture.stage_release("next-release", dot::version::COMMIT, true);
    let bin = fixture.home.join(".local/bin");
    std::fs::create_dir_all(&bin).expect("launcher directory");
    let launcher = bin.join("dot");
    std::os::unix::fs::symlink(fixture.root.join("dot"), &launcher).expect("launcher link");
    let output = fixture
        .command_via(&launcher, "update")
        .env("DOT_TEST_PROVIDER_RELEASES", &next)
        .env(
            "DOT_TEST_PROVIDER_PARENT_RECORD",
            fixture.home.join("provider-parents"),
        )
        .output()
        .expect("release update through a launcher symlink");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let parents = provider_parents(&fixture);
    assert_eq!(parents.len(), 2, "{parents:?}");
    assert_eq!(parents[0].0, parents[1].0);
    assert_eq!(
        parents[1].1,
        format!("{} update", fixture.root.join("dot").display())
    );
}
#[test]
fn checkout_reexec_continuation_keeps_the_update_lock_claim() {
    // The in-process continuation of a development checkout must hand its
    // hooks the same lock claim the first half had.
    let fixture = Fixture::new("shdeps-reexec-lock-claim");
    fixture.with_merge_hook(TOKEN_HOOK);
    let output = fixture
        .command()
        .env("DOT_TEST_PROVIDER_ADVANCE_SOURCE", "1")
        .env(
            "DOT_TEST_PROVIDER_ADVANCED",
            fixture.home.join("provider-advanced"),
        )
        .output()
        .expect("checkout reexec update");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(fixture.home.join("provider-advanced").exists());
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("hook-token")).expect("hook record"),
        "set|unset|unset\n"
    );
}

#[test]
fn managed_and_development_provider_sources_run_natively() {
    for (name, source) in [("managed", 0), ("pinned-dev", 1), ("latest-dev", 2)] {
        let rust = Fixture::new(&format!("shdeps-provider-{name}"));
        let rust_dev = (source > 0).then(|| rust.development(source == 1));
        let run = |fixture: &Fixture, dev: Option<&PathBuf>| {
            let mut command = fixture.command();
            command.env_remove("SHDEPS_LIB");
            if let Some(dev) = dev {
                command
                    .env("SHDEPS_GIT_DEV_DIR", dev)
                    .env("SHDEPS_DIR", fixture.home.join("missing-managed"));
                if source == 2 {
                    command.env("DOT_SHDEPS_UPDATE_POLICY", "latest");
                }
            } else {
                command
                    .env("SHDEPS_GIT_DEV_DIR", fixture.home.join("missing-dev"))
                    .env("SHDEPS_DIR", &fixture.provider);
            }
            command.output().expect("provider source update")
        };
        let rust_output = run(&rust, rust_dev.as_ref());
        assert_cli(&rust_output, 0, CHANGED, b"");
    }
}

#[test]
fn bootstrap_and_abi_failures_are_actionable_natively() {
    for (name, bootstrap, abi) in [("bootstrap", true, false), ("abi", false, true)] {
        let rust = Fixture::new(&format!("shdeps-provider-{name}"));
        if abi {
            let binary = rust.provider.join("shdeps");
            let body = std::fs::read_to_string(&binary)
                .expect("provider binary")
                .replace("printf 'abi:1", "printf 'abi:999");
            write_exec(&binary, body.as_bytes());
        }
        let run = |fixture: &Fixture| {
            fixture
                .command()
                .env(
                    "DOT_TEST_PROVIDER_BOOTSTRAP_FAIL",
                    if bootstrap { "1" } else { "0" },
                )
                .output()
                .expect("provider refusal")
        };
        assert_cli(&run(&rust), 1, UNAVAILABLE, b"");
    }
}

#[test]
fn provider_requires_owned_subprocess_cancellation_capability() {
    let rust = Fixture::new("shdeps-provider-capability-missing");
    let capability = rust.home.join("provider-capability");
    let output = rust
        .command()
        .env("DOT_TEST_PROVIDER_CAPABILITY_RECORD", &capability)
        .env("DOT_TEST_PROVIDER_REJECT_CAPABILITY", "1")
        .output()
        .expect("provider capability refusal");

    assert_cli(&output, 1, UNAVAILABLE, b"");
    assert_eq!(
        std::fs::read(&capability).expect("capability probe record"),
        b"owned-subprocess-cancellation-v1\nprompt-fifo-reader-before-event-v1\n\
          owned-subprocess-cancellation-v1\nprompt-fifo-reader-before-event-v1\n"
    );
    assert!(
        !rust.home.join("provider-record").exists(),
        "provider update ran without the required ownership capability"
    );
}

#[test]
fn provider_requires_reader_before_prompt_capability() {
    let rust = Fixture::new("shdeps-provider-prompt-capability-missing");
    let capability = rust.home.join("provider-capability");
    let output = rust
        .command()
        .env("DOT_TEST_PROVIDER_CAPABILITY_RECORD", &capability)
        .env("DOT_TEST_PROVIDER_REJECT_PROMPT_CAPABILITY", "1")
        .output()
        .expect("provider prompt capability refusal");

    assert_cli(&output, 1, UNAVAILABLE, b"");
    assert_eq!(
        std::fs::read(&capability).expect("capability probe record"),
        b"owned-subprocess-cancellation-v1\nprompt-fifo-reader-before-event-v1\n\
          owned-subprocess-cancellation-v1\nprompt-fifo-reader-before-event-v1\n"
    );
    assert!(
        !rust.home.join("provider-record").exists(),
        "provider update ran without the required prompt handshake capability"
    );
}

#[test]
fn missing_capability_at_matching_abi_forces_one_safe_refresh() {
    let rust = Fixture::new("shdeps-provider-capability-refresh");
    let refreshed = rust.home.join("provider-refreshed");
    let bootstraps = rust.home.join("provider-bootstraps");
    let output = rust
        .command()
        .env("DOT_TEST_PROVIDER_REQUIRE_REFRESH", "1")
        .env("DOT_TEST_PROVIDER_REFRESHED", &refreshed)
        .env("DOT_TEST_PROVIDER_BOOTSTRAP_RECORD", &bootstraps)
        .output()
        .expect("provider capability refresh");

    assert_cli(&output, 0, CHANGED, b"");
    assert!(
        refreshed.exists(),
        "capability mismatch did not refresh provider"
    );
    assert!(
        rust.home.join("provider-record").exists(),
        "refreshed provider was not invoked"
    );
    assert_eq!(
        std::fs::read(&bootstraps).expect("bootstrap record"),
        b"0 0\n0 1\n",
        "capability recovery must retry exactly once with forced bootstrap"
    );
}

#[test]
fn provider_accepts_owned_subprocess_cancellation_capability() {
    let rust = Fixture::new("shdeps-provider-capability-present");
    let capability = rust.home.join("provider-capability");
    let output = rust
        .command()
        .env("DOT_TEST_PROVIDER_CAPABILITY_RECORD", &capability)
        .output()
        .expect("provider capability acceptance");

    assert_cli(&output, 0, CHANGED, b"");
    assert_eq!(
        std::fs::read(&capability).expect("capability probe record"),
        b"owned-subprocess-cancellation-v1\nprompt-fifo-reader-before-event-v1\n"
    );
}

#[test]
fn provider_executes_the_exact_bytes_that_passed_both_capability_probes() {
    let rust = Fixture::new("shdeps-provider-immutable-selection");
    let replacement = rust.home.join("replacement-provider");
    let replacement_ran = rust.home.join("replacement-ran");
    write_exec(
        &replacement,
        format!(
            "#!/bin/sh\nprintf replaced >{}\nexit 0\n",
            replacement_ran.display()
        )
        .as_bytes(),
    );

    let output = rust
        .command()
        .env("DOT_TEST_PROVIDER_SWAP_AFTER_CAPABILITY", &replacement)
        .output()
        .expect("provider immutable-selection update");

    assert_cli(&output, 0, CHANGED, b"");
    assert!(
        !replacement_ran.exists(),
        "replacement bytes executed after the original provider passed validation"
    );
    assert!(
        rust.home.join("provider-record").exists(),
        "validated provider snapshot did not execute the update"
    );
    assert!(
        std::fs::read_dir(&rust.state)
            .expect("provider state directory")
            .all(|entry| !entry
                .expect("provider state entry")
                .file_name()
                .to_string_lossy()
                .starts_with(".dot-provider-snapshot-")),
        "private provider snapshot was not removed after update"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
fn assert_development_git_query_cancellation(subcommand: &str, query: &str) {
    let rust = Fixture::new(&format!("shdeps-development-git-{subcommand}"));
    let development_root = rust.development(false);
    let checkout = development_root.join("shdeps");
    let marker = rust.home.join("development-git-query-ready");
    let trace = rust.home.join("development-git-query-trace");
    let mut command = rust.command_for(subcommand);
    command
        .env("PATH", rust.development_git_path())
        .env(
            "DOT_TEST_REAL_GIT",
            fixture_command("git").expect("host Git"),
        )
        .env("DOT_TEST_DEVELOPMENT_CHECKOUT", &checkout)
        .env("DOT_TEST_DEVELOPMENT_GIT_QUERY", query)
        .env("DOT_TEST_DEVELOPMENT_GIT_MODE", "block")
        .env("DOT_TEST_DEVELOPMENT_GIT_READY", &marker)
        .env("DOT_TEST_DEVELOPMENT_GIT_TRACE", &trace)
        .env("SHDEPS_GIT_DEV_DIR", &development_root)
        .env("SHDEPS_DIR", &rust.provider)
        .env("DOT_SHDEPS_UPDATE_POLICY", "latest")
        .env_remove("SHDEPS_LIB");
    let mut dot = spawn_test_session(command);
    let query_pid = wait_for_pid(&marker, 10).unwrap_or_else(|| {
        panic!(
            "development Git query did not start; trace={}",
            String::from_utf8_lossy(&std::fs::read(&trace).unwrap_or_default())
        )
    });
    let mut query_process = EscapedProcess::from_identity(
        process_identity(query_pid).expect("development Git query identity"),
    );

    // SAFETY: the retained test child owns this exact positive Dot PID.
    let delivered = unsafe { libc::kill(dot.id(), libc::SIGTERM) } == 0;
    let completed = dot.wait_bounded(std::time::Duration::from_secs(5));
    let query_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !query_process.observe_stopped() && std::time::Instant::now() < query_deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let query_stopped = query_process.observe_stopped();
    if !query_stopped {
        query_process.stop();
    }
    let output = dot.reap_with_output().expect("reap cancelled Dot query");

    assert!(delivered, "deliver signal during {subcommand} {query}");
    assert!(completed, "{subcommand} {query} did not stop boundedly");
    assert!(query_stopped, "{subcommand} {query} subprocess survived");
    assert_eq!(
        output.status.code(),
        Some(143),
        "{subcommand} {query}: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
#[test]
fn signal_cancels_development_git_query_during_update() {
    assert_development_git_query_cancellation("update", "rev-parse --show-toplevel");
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
#[test]
fn signal_cancels_development_git_query_during_doctor() {
    assert_development_git_query_cancellation(
        "doctor",
        "config --local --get-all remote.origin.url",
    );
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
#[test]
fn development_git_queries_reject_unbounded_output_and_fall_back_safely() {
    for (index, query) in [
        "rev-parse --show-toplevel",
        "rev-parse --absolute-git-dir",
        "rev-parse --path-format=absolute --git-common-dir",
        "config --local --get-all remote.origin.url",
        "remote get-url --all origin",
    ]
    .into_iter()
    .enumerate()
    {
        let rust = Fixture::new(&format!("shdeps-development-git-overflow-{index}"));
        let development_root = rust.development(false);
        let checkout = development_root.join("shdeps");
        let ready = rust.home.join("development-git-overflow-ready");
        let stopped = rust.home.join("development-git-overflow-stopped");
        let trace = rust.home.join("development-git-overflow-trace");
        let mut command = rust.command();
        command
            .env("PATH", rust.development_git_path())
            .env(
                "DOT_TEST_REAL_GIT",
                fixture_command("git").expect("host Git"),
            )
            .env("DOT_TEST_DEVELOPMENT_CHECKOUT", &checkout)
            .env("DOT_TEST_DEVELOPMENT_GIT_QUERY", query)
            .env("DOT_TEST_DEVELOPMENT_GIT_MODE", "overflow")
            .env("DOT_TEST_DEVELOPMENT_GIT_READY", &ready)
            .env("DOT_TEST_DEVELOPMENT_GIT_STOPPED", &stopped)
            .env("DOT_TEST_DEVELOPMENT_GIT_TRACE", &trace)
            .env("SHDEPS_GIT_DEV_DIR", &development_root)
            .env("SHDEPS_DIR", &rust.provider)
            .env("DOT_SHDEPS_UPDATE_POLICY", "latest")
            .env_remove("SHDEPS_LIB");

        // Overflow teardown runs the full bounded session stop (TERM grace
        // plus verification) before the fallback update completes; budget it
        // like the sibling provider-overflow tests, not like a fast query.
        let output = bounded_output(command, 10);
        assert_cli(&output, 0, CHANGED, b"");
        assert!(ready.exists(), "query was not exercised: {query}");
        assert!(
            stopped.exists(),
            "overflowing query skipped cooperative teardown: {query}; trace={}",
            String::from_utf8_lossy(&std::fs::read(&trace).unwrap_or_default())
        );
    }
}

#[test]
fn bootstrap_stderr_is_preserved_natively() {
    let rust = Fixture::new("shdeps-provider-bootstrap-stderr");
    let combined_path = rust.home.join("combined-output");
    let combined = std::fs::File::create(&combined_path).expect("combined output");
    let mut command = rust.command();
    command
        .env("DOT_TEST_PROVIDER_BOOTSTRAP_DIAGNOSTIC", "1")
        .stdout(Stdio::from(
            combined.try_clone().expect("clone combined stdout"),
        ))
        .stderr(Stdio::from(combined));
    let status = command.status().expect("provider update");
    let output = std::fs::read(combined_path).expect("read combined output");

    assert_eq!(
        status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output)
    );
    let tools_open = output
        .windows(b"checking configured dependencies".len())
        .position(|window| window == b"checking configured dependencies")
        .expect("Tools stage start");
    let diagnostic = output
        .windows(b"bootstrap diagnostic".len())
        .position(|window| window == b"bootstrap diagnostic")
        .expect("bootstrap diagnostic");
    let tools_close = output
        .windows(b"1 changed".len())
        .position(|window| window == b"1 changed")
        .expect("Tools stage close");
    assert!(
        diagnostic < tools_open && tools_open < tools_close,
        "bootstrap diagnostic was not emitted at its execution point: {}",
        String::from_utf8_lossy(&output)
    );
}

#[test]
fn verbose_provider_events_render_in_order_natively() {
    let rust = Fixture::new("shdeps-provider-verbose");
    let run = |fixture: &Fixture| {
        fixture
            .command()
            .arg("--verbose")
            .env("DOT_TEST_PROVIDER_VERBOSE_EVENTS", "1")
            .output()
            .expect("verbose provider update")
    };
    let expected = b"[1/4] Overlays   running  checking overlay links                         Ns\n[1/4] Overlays   ok       0 overlays current                             Ns\n[2/4] Tools      running  checking configured dependencies               Ns\n[2/4] Tools      running  Resolving          [####----] 1/2              Ns\n  warning  provider warning\n  Cargo\n  changed  ripgrep                      installed\n[2/4] Tools      changed  1 changed                                      Ns\n[3/4] Configs    running  checking config hooks                          Ns\n[3/4] Configs    ok       no config hooks                                Ns\n[4/4] Cleanup    running  normalizing worktree                           Ns\n[4/4] Cleanup    ok       no base repo                                   Ns\nDone in Ns. Reload your shell: source ~/.bashrc\n";
    assert_cli(&run(&rust), 0, expected, b"");
}

#[test]
fn provider_capture_preserves_large_partial_lines_and_trailing_output() {
    let rust = Fixture::new("shdeps-provider-large-output");
    let output = rust
        .command()
        .env("DOT_TEST_PROVIDER_LARGE_OUTPUT", "1")
        .output()
        .expect("large provider output");
    let mut stderr = vec![b' '; 299_999];
    stderr.extend_from_slice(b"y\nprovider stderr tail\n");

    assert_cli(&output, 0, CHANGED, &stderr);
}

#[test]
fn active_newline_free_provider_streams_fail_boundedly() {
    for stream in ["stdout", "stderr"] {
        let rust = Fixture::new(&format!("shdeps-provider-{stream}-overflow"));
        let stopped = rust.home.join("provider-overflow-stopped");
        let mut command = rust.command();
        command
            .env("DOT_TEST_PROVIDER_OVERFLOW_STREAM", stream)
            .env(
                "DOT_TEST_PROVIDER_OVERFLOW_PID",
                rust.home.join("provider-overflow-pid"),
            )
            .env("DOT_TEST_PROVIDER_OVERFLOW_STOPPED", &stopped);
        let output = bounded_output(command, 10);

        assert_eq!(
            output.status.code(),
            Some(1),
            "{stream} overflow was accepted: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stopped.exists(), "{stream} overflow skipped TERM teardown");
        assert!(
            output.stdout.len() <= 2 * 1024 * 1024 && output.stderr.len() <= 2 * 1024 * 1024,
            "{stream} overflow escaped the aggregate capture bound"
        );
    }
}

#[test]
fn many_small_provider_events_exhaust_one_run_budget() {
    let rust = Fixture::new("shdeps-provider-many-events");
    let stopped = rust.home.join("provider-many-events-stopped");
    let mut command = rust.command();
    command
        .env("DOT_TEST_PROVIDER_MANY_EVENTS", "1")
        .env(
            "DOT_TEST_PROVIDER_MANY_EVENTS_PID",
            rust.home.join("provider-many-events-pid"),
        )
        .env("DOT_TEST_PROVIDER_MANY_EVENTS_STOPPED", &stopped);
    let output = bounded_output(command, 5);

    assert_eq!(
        output.status.code(),
        Some(1),
        "many small frames were accepted: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stopped.exists(), "event overflow skipped TERM teardown");
    assert_eq!(
        output
            .stderr
            .windows(b"Shdeps provider output exceeded its safety limit".len())
            .filter(|window| *window == b"Shdeps provider output exceeded its safety limit")
            .count(),
        1,
        "provider output limit did not have one stable diagnostic: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output
            .stdout
            .windows(b"checking config hooks".len())
            .any(|window| window == b"checking config hooks"),
        "a later update stage ran after provider overflow"
    );
    assert!(
        output.stdout.len() <= 2 * 1024 * 1024 && output.stderr.len() <= 2 * 1024 * 1024,
        "provider output escaped the cumulative bound"
    );
}

#[test]
fn bootstrap_and_api_probe_output_are_capped() {
    for variable in [
        "DOT_TEST_PROVIDER_BOOTSTRAP_OVERFLOW",
        "DOT_TEST_PROVIDER_ABI_OVERFLOW",
        "DOT_TEST_PROVIDER_CAPABILITY_OVERFLOW",
    ] {
        let rust = Fixture::new(&format!(
            "shdeps-provider-{}",
            variable.to_ascii_lowercase()
        ));
        let mut command = rust.command();
        command.env(variable, "1");
        let output = bounded_output(command, 10);

        assert_eq!(
            output.status.code(),
            Some(1),
            "{variable} was accepted: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stdout.len() <= 2 * 1024 * 1024 && output.stderr.len() <= 2 * 1024 * 1024,
            "{variable} escaped the aggregate capture bound"
        );
    }
}

#[test]
fn provider_prompt_rendezvous_acknowledges_natively() {
    let rust = Fixture::new("shdeps-provider-prompt");
    let path = PathBuf::from(rust.closed_tool_path());
    let _ = std::fs::remove_file(path.join("mkfifo"));
    let mut command = rust.command();
    command
        .env("PATH", &path)
        .env("DOT_TEST_PROVIDER_PROMPT", "1")
        .env(
            "DOT_TEST_PROVIDER_PROMPT_RECORD",
            rust.home.join("prompt-record"),
        );
    let output = bounded_output(command, 10);
    assert_cli(&output, 0, CHANGED, b"");
    assert_eq!(
        std::fs::read(rust.home.join("prompt-record")).expect("native prompt acknowledgment"),
        b"ready\n"
    );
}

#[test]
fn combined_capture_keeps_the_order_across_streams() {
    // The interleaving tests read stdout and stderr as one stream, so the
    // capture itself must keep their order. Through `test-timeout-v1`, a
    // shared pipe got one relay per stream wherever the wrapper cannot prove
    // both descriptors are one open file description (always on macOS), and
    // the two relays reordered lines: the live-row erase landed after the
    // stderr line it preceded. (On Linux the wrapper usually proves the
    // shared description and uses one copier, so a pipe capture would pass
    // there; this guards the macOS case.)
    let scratch = TempDir::new_exec("combined-capture-order").expect("scratch");
    let script = scratch.path().join("alternate");
    write_exec(
        &script,
        b"#!/bin/sh\ni=0\nwhile [ $i -lt 200 ]; do\n  printf 'o%d\\n' $i\n  printf 'e%d\\n' $i >&2\n  i=$((i + 1))\ndone\n",
    );
    let (code, output) = bounded_combined_output(Command::new(&script), 20);
    // The wrapper's diagnostics land in the same file as the script's output,
    // so show it all on failure rather than only a bare exit code.
    assert_eq!(
        code,
        Some(0),
        "combined output: {}",
        String::from_utf8_lossy(&output)
    );
    let expected: String = (0..200).map(|i| format!("o{i}\ne{i}\n")).collect();
    assert_eq!(String::from_utf8_lossy(&output), expected);
}

#[test]
fn provider_stderr_mid_stage_starts_its_own_line() {
    // With the Tools row live, a provider diagnostic used to be appended to
    // the unfinished row (and a fragmented one could be split by a redraw).
    let fixture = Fixture::new("shdeps-provider-midstage-stderr");
    let mut command = fixture.command();
    command
        .env("DOT_UI_FORCE_LIVE", "1")
        .env("DOT_TEST_PROVIDER_MIDSTAGE_STDERR", "1");
    let (code, output) = bounded_combined_output(command, 20);
    let text = String::from_utf8_lossy(&output);
    assert_eq!(code, Some(0), "{text}");
    let at = output
        .windows(b"error: provider diagnostic\n".len())
        .position(|window| window == b"error: provider diagnostic\n")
        .unwrap_or_else(|| panic!("diagnostic missing or split: {text:?}"));
    // The bytes right before it erase the live Tools row, so the message
    // starts at column zero instead of after the row's elapsed stamp.
    assert!(
        output[..at].ends_with(b"\r\x1b[K"),
        "diagnostic glued to the live row: {text:?}"
    );
    // Piped without live mode, the same run passes the diagnostic through
    // as one plain line with no terminal control bytes.
    let mut plain = fixture.command();
    plain.env("DOT_TEST_PROVIDER_MIDSTAGE_STDERR", "1");
    let output = bounded_output(plain, 20);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stderr, b"error: provider diagnostic\n");
    assert!(
        !output
            .stdout
            .iter()
            .any(|byte| *byte == b'\r' || *byte == 0x1b),
        "{output:?}"
    );
}

#[test]
fn provider_prompt_pauses_the_live_heartbeat() {
    // While the provider asks on the terminal (sudo), the heartbeat must not
    // redraw the row over its question; the next event resumes rendering.
    let fixture = Fixture::new("shdeps-provider-prompt-heartbeat");
    let mut command = fixture.command();
    command
        .env("DOT_UI_FORCE_LIVE", "1")
        .env("DOT_TEST_PROVIDER_PROMPT", "1")
        .env("DOT_TEST_PROVIDER_PROMPT_HOLD", "2.5")
        .env(
            "DOT_TEST_PROVIDER_PROMPT_RECORD",
            fixture.home.join("prompt-record"),
        );
    let output = bounded_output(command, 30);
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // The prompt clears the row (a bare erase); the next thing drawn is the
    // event that ended the prompt, not a heartbeat redraw of the old row.
    // That next row starts with its own erase, so the prompt's clear shows up
    // as two erases in a row (nothing else in this run draws an empty row).
    let cleared = b"\r\x1b[K\r\x1b[K";
    let at = output
        .stdout
        .windows(cleared.len())
        .position(|window| window == cleared)
        .unwrap_or_else(|| panic!("prompt never cleared the row: {text:?}"))
        + cleared.len();
    let next_row = output.stdout[at..]
        .split(|byte| *byte == b'\r')
        .next()
        .unwrap_or_default();
    let next_row = String::from_utf8_lossy(next_row);
    assert!(
        next_row.contains("Installing"),
        "redrawn during the prompt: {next_row:?} in {text:?}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn provider_prompt_row_returns_once_the_password_is_read() {
    // After a sudo prompt the Tools row stayed erased, its timer frozen,
    // until the provider's next event, which a long authenticated install
    // may not send for minutes. Once the terminal's echo goes off (sudo
    // reading) and back on (done), the row comes back.
    let fixture = Fixture::new("shdeps-provider-prompt-echo");
    let mut command = fixture.command();
    command
        .env("DOT_TEST_PROVIDER_PROMPT", "1")
        .env("DOT_TEST_PROVIDER_PROMPT_ECHO", "1")
        .env(
            "DOT_TEST_PROVIDER_PROMPT_RECORD",
            fixture.home.join("prompt-record"),
        );
    let (dot, mut terminal) = spawn_on_pty(command);
    let (exited, mut output) =
        wait_bounded_draining(&dot, &mut terminal, std::time::Duration::from_secs(30));
    output.extend_from_slice(&read_nonblocking_to_end(
        &mut terminal,
        std::time::Duration::from_secs(5),
    ));
    let mut dot = dot;
    let status = dot.reap().expect("reap PTY-backed Dot");
    let text = String::from_utf8_lossy(&output);
    assert!(exited && status.success(), "{status:?}: {text:?}");
    // Nothing redraws over either question (the retry comes while echo is
    // briefly back on), and the row is back before the quiet install that
    // follows says anything.
    let find = |haystack: &[u8], needle: &[u8], from: usize| {
        haystack[from..]
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|at| from + at)
            .unwrap_or_else(|| panic!("missing {:?}: {text:?}", String::from_utf8_lossy(needle)))
    };
    let asked = find(&output, b"[sudo] password: ", 0);
    let again = find(&output, b"[sudo] password: ", asked + 1);
    let finished = find(&output, b"install finished", again);
    let row = b"checking configured dependencies";
    let prompting = &output[asked..again];
    assert!(
        !prompting.windows(row.len()).any(|window| window == row),
        "redrawn over the password prompts: {:?}",
        String::from_utf8_lossy(prompting)
    );
    let quiet = &output[again..finished];
    assert!(
        quiet.windows(row.len()).any(|window| window == row),
        "row did not return during the quiet install: {:?}",
        String::from_utf8_lossy(quiet)
    );
    // A later question, after the row came back, pauses the redraws again.
    let late = find(&output, b"[sudo] password again: ", finished);
    let answered = find(&output, b"answered", late);
    let asking = &output[late..answered];
    assert!(
        !asking.windows(row.len()).any(|window| window == row),
        "redrawn over a later prompt: {:?}",
        String::from_utf8_lossy(asking)
    );
    // Not even by the event that says what the update waits for.
    assert!(
        !asking.contains(&0x1b),
        "drawn over a later prompt: {:?}",
        String::from_utf8_lossy(asking)
    );
}

#[test]
fn provider_prompt_is_not_acknowledged_after_cancellation() {
    let rust = Fixture::new("shdeps-provider-cancelled-prompt");
    let prompt_record = rust.home.join("prompt-record");
    let mut command = rust.command();
    command
        .env("DOT_TEST_PROVIDER_PROMPT_AFTER_SIGNAL", "1")
        .env("DOT_TEST_PROVIDER_PROMPT_RECORD", &prompt_record);
    let output = bounded_output(command, 10);

    assert_eq!(
        output.status.code(),
        Some(130),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !prompt_record.exists(),
        "provider prompt was acknowledged after SIGINT"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn provider_final_prompt_is_not_acknowledged_after_conventional_interrupt() {
    let fixture = Fixture::new("shdeps-provider-final-cancelled-prompt");
    let tmp = fixture.home.join("tmp");
    let prompt_path_file = fixture.home.join("prompt-path");
    let prompt_release = fixture.home.join("prompt-release");
    std::fs::create_dir(&tmp).expect("provider prompt temporary directory");
    let mut command = fixture.command();
    command
        .env("TMPDIR", &tmp)
        .env("DOT_TEST_PROVIDER_FINAL_PROMPT_EXIT_CODE", "130")
        .env("DOT_TEST_PROVIDER_PROMPT_PATH", &prompt_path_file)
        .env("DOT_TEST_PROVIDER_PROMPT_RELEASE", &prompt_release)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut dot = spawn_test_session(command);
    assert!(
        wait_for_nonempty(&prompt_path_file, 10),
        "provider did not publish its prompt FIFO"
    );
    let prompt_path = PathBuf::from(
        std::fs::read_to_string(&prompt_path_file)
            .expect("read provider prompt FIFO path")
            .trim(),
    );
    assert!(
        prompt_path.starts_with(&tmp),
        "provider published a prompt FIFO outside the fixture: {}",
        prompt_path.display()
    );
    let mut prompt_reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&prompt_path)
        .expect("open provider prompt FIFO observer");
    std::fs::write(&prompt_release, b"ready\n").expect("release final prompt provider");

    assert!(
        dot.wait_bounded(std::time::Duration::from_secs(10)),
        "Dot did not exit after provider status 130"
    );
    let acknowledgment =
        read_nonblocking_to_end(&mut prompt_reader, std::time::Duration::from_secs(5));
    let status = dot.reap().expect("reap Dot after final prompt");

    assert_eq!(status.code(), Some(130));
    assert!(
        acknowledgment.is_empty(),
        "Dot acknowledged a final prompt after provider interruption: {acknowledgment:?}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn provider_complete_final_prompt_is_not_acknowledged_after_conventional_interrupt() {
    let fixture = Fixture::new("shdeps-provider-complete-final-cancelled-prompt");
    let tmp = fixture.home.join("tmp");
    let prompt_path_file = fixture.home.join("prompt-path");
    let prompt_release = fixture.home.join("prompt-release");
    let provider_pid_file = fixture.home.join("provider-pid");
    std::fs::create_dir(&tmp).expect("provider prompt temporary directory");
    let mut command = fixture.command();
    command
        .env("TMPDIR", &tmp)
        .env("DOT_TEST_PROVIDER_FINAL_PROMPT_EXIT_CODE", "130")
        .env("DOT_TEST_PROVIDER_FINAL_PROMPT_NEWLINE", "1")
        .env("DOT_TEST_PROVIDER_FINAL_PID", &provider_pid_file)
        .env("DOT_TEST_PROVIDER_PROMPT_PATH", &prompt_path_file)
        .env("DOT_TEST_PROVIDER_PROMPT_RELEASE", &prompt_release)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut dot = spawn_test_session(command);
    assert!(
        wait_for_nonempty(&prompt_path_file, 10),
        "provider did not publish its prompt FIFO"
    );
    let prompt_path = PathBuf::from(
        std::fs::read_to_string(&prompt_path_file)
            .expect("read provider prompt FIFO path")
            .trim(),
    );
    assert!(
        prompt_path.starts_with(&tmp),
        "provider published a prompt FIFO outside the fixture: {}",
        prompt_path.display()
    );
    let mut prompt_reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&prompt_path)
        .expect("open provider prompt FIFO observer");
    let provider_pid = wait_for_pid(&provider_pid_file, 10).expect("final prompt provider pid");
    // Freeze Dot before releasing the provider so the complete JSONL record
    // and exit status are both published before the supervisor can drain.
    // The freeze must be observed, not merely requested: SIGSTOP is
    // asynchronous, and releasing on kill alone lets a live tick win the
    // provider's write-then-exit race and acknowledge the staged prompt.
    // SAFETY: the fixture owns this positive Dot child.
    assert_eq!(unsafe { libc::kill(dot.id(), libc::SIGSTOP) }, 0);
    assert!(
        wait_for_stopped(dot.id(), 10),
        "Dot did not stop before the provider release"
    );
    std::fs::write(&prompt_release, b"ready\n").expect("release final prompt provider");
    let exit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while process_running_pid(provider_pid) && std::time::Instant::now() < exit_deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        !process_running_pid(provider_pid),
        "final prompt provider did not publish its exit before Dot resumed"
    );
    // SAFETY: the same fixture-owned Dot child is deliberately stopped above.
    assert_eq!(unsafe { libc::kill(dot.id(), libc::SIGCONT) }, 0);

    assert!(
        dot.wait_bounded(std::time::Duration::from_secs(10)),
        "Dot did not exit after provider status 130"
    );
    let acknowledgment =
        read_nonblocking_to_end(&mut prompt_reader, std::time::Duration::from_secs(5));
    let status = dot.reap().expect("reap Dot after complete final prompt");

    assert_eq!(status.code(), Some(130));
    assert!(
        acknowledgment.is_empty(),
        "Dot acknowledged a complete final prompt after provider interruption: {acknowledgment:?}"
    );
}

#[test]
fn provider_inherits_parent_session_for_interactive_prompts() {
    let rust = Fixture::new("shdeps-provider-parent-topology");
    let provider_pid_file = rust.home.join("provider-topology-pid");
    let release = rust.home.join("provider-topology-release");
    let child = rust
        .command()
        .env("DOT_TEST_PROVIDER_PARENT_TOPOLOGY", "1")
        .env("DOT_TEST_PROVIDER_TOPOLOGY_PID", &provider_pid_file)
        .env("DOT_TEST_PROVIDER_TOPOLOGY_RELEASE", &release)
        .spawn()
        .expect("provider update");
    let provider_pid = wait_for_pid(&provider_pid_file, 10).expect("provider pid");
    let dot_pid = child.id() as i32;
    let same_session = process_session(provider_pid) == process_session(dot_pid);
    let same_group = process_group(provider_pid) == process_group(dot_pid);
    std::fs::write(&release, b"ready\n").expect("release provider");
    let output = child.wait_with_output().expect("provider output");

    assert_cli(&output, 0, CHANGED, b"");
    assert!(
        same_session && same_group,
        "provider did not inherit Dot's terminal topology"
    );
}

#[test]
fn provider_output_relayed_before_signal_is_not_discarded() {
    let rust = Fixture::new("shdeps-provider-live-output");
    let provider_pid_file = rust.home.join("provider-live-pid");
    let stdout_path = rust.home.join("provider-live-stdout");
    let stderr_path = rust.home.join("provider-live-stderr");
    let stdout = std::fs::File::create(&stdout_path).expect("provider stdout");
    let stderr = std::fs::File::create(&stderr_path).expect("provider stderr");
    let mut command = rust.command();
    command
        .arg("--verbose")
        .env("DOT_TEST_PROVIDER_LIVE_OUTPUT", "1")
        .env("DOT_TEST_PROVIDER_LIVE_PID", &provider_pid_file)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    let mut child = spawn_test_session(command);
    let provider_pid = wait_for_pid(&provider_pid_file, 10).expect("provider pid");
    let provider_identity = process_identity(provider_pid).expect("observe live provider identity");
    let mut provider = EscapedProcess::from_identity(provider_identity);
    let live_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut stdout_live = false;
    let mut stderr_live = false;
    while std::time::Instant::now() < live_deadline {
        stdout_live = std::fs::read(&stdout_path).is_ok_and(|bytes| {
            bytes
                .windows(b"provider live stdout".len())
                .any(|window| window == b"provider live stdout")
        });
        stderr_live = std::fs::read(&stderr_path).is_ok_and(|bytes| {
            bytes
                .windows(b"provider live stderr".len())
                .any(|window| window == b"provider live stderr")
        });
        if stdout_live && stderr_live {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // The retained, unreaped child keeps this positive PID from being reused.
    assert_eq!(unsafe { libc::kill(child.id(), libc::SIGINT) }, 0);
    let completed = child.wait_bounded(std::time::Duration::from_secs(5));
    let provider_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !provider.observe_stopped() && std::time::Instant::now() < provider_deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let provider_survived = !provider.observe_stopped();
    if provider_survived {
        provider.stop();
    }
    assert!(
        completed,
        "Dot did not finish after interrupting live output"
    );
    assert!(!provider_survived, "provider survived output cancellation");
    let status = child.reap().expect("provider output status");
    let stdout = std::fs::read(&stdout_path).expect("read provider stdout");
    let stderr = std::fs::read(&stderr_path).expect("read provider stderr");

    assert_eq!(status.code(), Some(130));
    assert!(
        stdout_live,
        "provider stdout was not delivered before SIGINT"
    );
    assert!(
        stderr_live,
        "provider stderr was not delivered before SIGINT"
    );
    assert_eq!(
        stdout
            .windows(b"provider live stdout".len())
            .filter(|window| *window == b"provider live stdout")
            .count(),
        1,
        "provider stdout was lost or replayed: {}",
        String::from_utf8_lossy(&stdout)
    );
    assert_eq!(
        stderr
            .windows(b"provider live stderr".len())
            .filter(|window| *window == b"provider live stderr")
            .count(),
        1,
        "provider stderr was lost or replayed: {}",
        String::from_utf8_lossy(&stderr)
    );
}

#[test]
fn signal_interrupts_backpressured_provider_relay() {
    use std::io::Read as _;

    let rust = Fixture::new("shdeps-provider-backpressure");
    let provider_pid_file = rust.home.join("provider-backpressure-pid");
    let signal_file = rust.home.join("provider-backpressure-signal");
    let (reader, writer) = std::os::unix::net::UnixStream::pair().expect("stdout pair");
    let mut command = rust.command();
    command
        .env("PATH", rust.closed_tool_path())
        .env("DOT_TEST_PROVIDER_BACKPRESSURE", "1")
        .env("DOT_TEST_PROVIDER_BACKPRESSURE_PID", &provider_pid_file)
        .env("DOT_TEST_PROVIDER_BACKPRESSURE_SIGNAL", &signal_file)
        .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
        .stderr(Stdio::null());
    let mut child = spawn_test_session(command);
    let dot_pid = child.id();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(reader);
        let mut observed = Vec::new();
        let mut byte = [0];
        loop {
            match reader.read(&mut byte) {
                Ok(0) | Err(_) => return false,
                Ok(_) => observed.push(byte[0]),
            }
            if observed.ends_with(b"PROVIDER-BLOCKED") {
                break;
            }
        }
        let _ = started_tx.send(());
        let _ = release_rx.recv();
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
        true
    });
    let mut provider = wait_for_pid(&provider_pid_file, 10)
        .and_then(process_identity)
        .map(EscapedProcess::from_identity);
    let rendering_started = provider.is_some()
        && started_rx
            .recv_timeout(std::time::Duration::from_secs(15))
            .is_ok();
    let delivered = if rendering_started {
        // SAFETY: the fixture owns this positive Dot child and SIGINT is valid.
        (unsafe { libc::kill(dot_pid, libc::SIGINT) }) == 0
    } else {
        false
    };
    let mut completed = child.wait_bounded(std::time::Duration::from_secs(3));
    let blocked = !completed;
    let _ = release_tx.send(());
    if !completed {
        completed = child.wait_bounded(std::time::Duration::from_secs(2));
    }
    let provider_stopped = provider.as_mut().is_some_and(|provider| {
        let death_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !provider.observe_stopped() && std::time::Instant::now() < death_deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let stopped = provider.observe_stopped();
        if !stopped {
            provider.stop();
        }
        stopped
    });
    if !completed {
        panic!("provider did not exit after releasing its output sink");
    }
    let status = child.reap().expect("provider exit");
    let marker_observed = reader.join().expect("provider output reader");

    assert!(
        rendering_started,
        "provider relay never reached its output sink"
    );
    assert!(marker_observed, "provider output marker was not observed");
    assert!(delivered, "SIGINT was not delivered to Dot");
    assert!(!blocked, "signal left Dot blocked on provider output");
    assert_eq!(status.code(), Some(130));
    assert_eq!(
        std::fs::read(&signal_file).expect("provider signal marker"),
        b"TERM\n"
    );
    assert!(
        provider_stopped,
        "provider survived backpressure cancellation"
    );
}

#[test]
fn trusted_provider_exit_interrupts_an_undrained_cli_pipe_without_a_signal() {
    let rust = Fixture::new("shdeps-provider-exit-backpressure");
    let provider_pid_file = rust.home.join("provider-exit-backpressure-pid");
    // A regular file, never a pipe: it cannot apply backpressure to the
    // child, and its bytes survive to explain a status mismatch (the
    // undrained stdout socket intentionally stays unread).
    let stderr_file = rust.home.join("provider-exit-backpressure-stderr.log");
    let (reader, writer) = std::os::unix::net::UnixStream::pair().expect("stdout pair");
    let mut command = rust.command();
    command
        .env("PATH", rust.closed_tool_path())
        .env("DOT_TEST_PROVIDER_BACKPRESSURE_EXIT130", "1")
        .env("DOT_TEST_PROVIDER_BACKPRESSURE_PID", &provider_pid_file)
        .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
        .stderr(Stdio::from(
            std::fs::File::create(&stderr_file).expect("stderr capture"),
        ));
    let mut child = spawn_test_session(command);
    let provider_pid = wait_for_pid(&provider_pid_file, 10).expect("provider pid");
    // A fast provider can exit between its pidfile write and our identity
    // query; ESRCH there proves the stopped end-state this test asserts.
    let mut provider =
        wait_for_identity_or_exit(provider_pid, 10).map(EscapedProcess::from_identity);
    let exited_before_identity = provider.is_none();

    let completed = child.wait_bounded(std::time::Duration::from_secs(5));
    if !completed {
        let _ = child.signal_leader_group(libc::SIGKILL);
        if let Some(provider) = provider.as_mut() {
            provider.stop();
        }
    }
    let status = child.reap().expect("provider backpressure status");
    drop(reader);

    assert!(
        completed,
        "trusted provider exit 130 remained blocked on an unread output pipe"
    );
    let stderr_text = std::fs::read_to_string(&stderr_file).unwrap_or_default();
    assert_eq!(status.code(), Some(130), "dot stderr:\n{stderr_text}");
    assert!(
        exited_before_identity
            || provider
                .as_mut()
                .expect("provider handle")
                .observe_stopped(),
        "trusted provider survived its terminal cancellation status"
    );
}

#[test]
fn provider_post_exit_stdout_is_drained_before_verifying_descendant_exit() {
    assert_provider_post_exit_output("stdout");
}

#[test]
fn provider_post_exit_stderr_is_drained_before_verifying_descendant_exit() {
    assert_provider_post_exit_output("stderr");
}

#[test]
fn provider_retained_lease_failure_identifies_the_operation_once() {
    let fixture = Fixture::new("shdeps-provider-retained-lease-context");
    let stop = fixture.home.join("holder-stop");
    let _stop_on_unwind = StopFileOnDrop(stop.clone());
    let mut command = fixture.command();
    command
        .env("DOT_TEST_PROVIDER_POST_EXIT_STREAM", "stdout")
        .env(
            "DOT_TEST_PROVIDER_POST_EXIT_HELPER",
            fixture.post_exit_output_helper(),
        )
        .env("DOT_TEST_PROVIDER_POST_EXIT_HOLD", &stop);
    let output = bounded_output(command, 10);
    std::fs::write(&stop, b"stop\n").expect("release retained lease holder");
    assert_eq!(output.status.code(), Some(125));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("DOT_TEARDOWN_FAIL: shdeps update:").count(),
        1,
        "teardown diagnostic did not identify its provider operation: {stderr}"
    );
    assert!(stderr.contains("lifetime lease"), "missing cause: {stderr}");
}

#[test]
fn provider_retained_lease_diagnostic_erases_the_live_progress_row() {
    let fixture = Fixture::new("shdeps-provider-retained-lease-live");
    let stop = fixture.home.join("holder-stop");
    let _stop_on_unwind = StopFileOnDrop(stop.clone());
    let mut command = fixture.command();
    command
        .env("DOT_UI_FORCE_LIVE", "1")
        .env("DOT_TEST_PROVIDER_POST_EXIT_STREAM", "stdout")
        .env(
            "DOT_TEST_PROVIDER_POST_EXIT_HELPER",
            fixture.post_exit_output_helper(),
        )
        .env("DOT_TEST_PROVIDER_POST_EXIT_HOLD", &stop);
    let (code, bytes) = bounded_combined_output(command, 10);
    std::fs::write(&stop, b"stop\n").expect("release retained live lease holder");
    assert_eq!(code, Some(125));
    let diagnostic = b"DOT_TEARDOWN_FAIL: shdeps update:";
    let at = bytes
        .windows(diagnostic.len())
        .position(|window| window == diagnostic)
        .unwrap_or_else(|| panic!("diagnostic missing: {}", String::from_utf8_lossy(&bytes)));
    assert!(
        bytes[..at].ends_with(b"\r\x1b[K"),
        "teardown diagnostic glued to live row: {}",
        String::from_utf8_lossy(&bytes)
    );
}

#[test]
fn prune_retained_lease_failure_identifies_the_operation_once() {
    let fixture = Fixture::new("shdeps-prune-retained-lease-context");
    let stop = fixture.home.join("holder-stop");
    let _stop_on_unwind = StopFileOnDrop(stop.clone());
    let mut command = pruning(&fixture, Some("always"));
    command
        .env(
            "DOT_TEST_PROVIDER_POST_EXIT_HELPER",
            fixture.post_exit_output_helper(),
        )
        .env("DOT_TEST_PROVIDER_PRUNE_POST_EXIT_HOLD", &stop);
    let output = bounded_output(command, 10);
    std::fs::write(&stop, b"stop\n").expect("release retained prune lease holder");
    assert_eq!(output.status.code(), Some(125));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches("DOT_TEARDOWN_FAIL: shdeps prune:").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("lifetime lease"), "missing cause: {stderr}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn provider_post_exit_draining_does_not_acknowledge_cancelled_prompts() {
    let fixture = Fixture::new("shdeps-provider-post-exit-cancelled-prompt");
    let prompt_path_file = fixture.home.join("prompt-path");
    let release = fixture.home.join("writer-release");
    let finished = fixture.home.join("writer-finished");
    let mut command = fixture.command();
    command
        .env("DOT_TEST_PROVIDER_POST_EXIT_STREAM", "stdout")
        .env(
            "DOT_TEST_PROVIDER_POST_EXIT_HELPER",
            fixture.post_exit_output_helper(),
        )
        .env("DOT_TEST_PROVIDER_POST_EXIT_DONE", &finished)
        .env("DOT_TEST_PROVIDER_POST_EXIT_PROMPT_PATH", &prompt_path_file)
        .env("DOT_TEST_PROVIDER_POST_EXIT_RELEASE", &release)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut dot = spawn_test_session(command);
    assert!(
        wait_for_nonempty(&prompt_path_file, 10),
        "provider did not publish prompt FIFO"
    );
    let prompt_path = std::fs::read_to_string(&prompt_path_file).expect("prompt FIFO path");
    let mut observer = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(prompt_path)
        .expect("open prompt FIFO observer");
    std::fs::write(&release, b"ready\n").expect("release post-exit provider");
    assert!(
        dot.wait_bounded(std::time::Duration::from_secs(10)),
        "Dot did not exit"
    );
    let status = dot.reap().expect("reap interrupted Dot");
    let acknowledgement = read_nonblocking_to_end(&mut observer, std::time::Duration::from_secs(2));
    assert_eq!(status.code(), Some(130));
    assert!(finished.exists(), "post-exit writer never finished");
    assert!(
        acknowledgement.is_empty(),
        "cancelled prompt was acknowledged: {acknowledgement:?}"
    );
}

/// Removing post-exit capture draining must fail even though the provider
/// leader exits successfully: its finite child needs that drain to finish.
fn assert_provider_post_exit_output(stream: &str) {
    let fixture = Fixture::new(&format!("shdeps-provider-post-exit-{stream}"));
    let finished = fixture.home.join("writer-finished");
    let mut command = fixture.command();
    command
        .env("DOT_TEST_PROVIDER_POST_EXIT_STREAM", stream)
        .env(
            "DOT_TEST_PROVIDER_POST_EXIT_HELPER",
            fixture.post_exit_output_helper(),
        )
        .env("DOT_TEST_PROVIDER_POST_EXIT_DONE", &finished);
    let output = bounded_output(command, 10);
    assert_eq!(
        output.status.code(),
        Some(0),
        "finite post-exit {stream} writer caused teardown failure: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(finished.exists(), "finite post-exit writer never finished");
    let bytes = if stream == "stdout" {
        &output.stdout
    } else {
        &output.stderr
    };
    assert_eq!(
        bytes
            .windows(b"lease-flush:".len())
            .filter(|chunk| *chunk == b"lease-flush:")
            .count(),
        64,
        "post-exit {stream} output was lost"
    );
}

#[test]
fn provider_exit_does_not_wait_for_or_leak_stdout_descendants() {
    let rust = Fixture::new("shdeps-provider-stdout-descendant");
    let pid_file = rust.home.join("descendant-pid");
    let mut command = rust.command();
    command
        .env("DOT_TEST_PROVIDER_LEAK_STDOUT", "1")
        .env("DOT_TEST_PROVIDER_DESCENDANT_PID", &pid_file);
    let output = bounded_output(command, 10);
    assert_cli(&output, 0, CHECKED, b"");
    let pid = std::fs::read_to_string(pid_file)
        .expect("descendant pid")
        .trim()
        .to_string();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while process_running(&pid) && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(
        !process_running(&pid),
        "provider descendant {pid} remained running"
    );
}

#[test]
fn provider_exit_does_not_wait_for_escaped_session_output_holders() {
    for stream in ["stdout", "stderr"] {
        let rust = Fixture::new(&format!("shdeps-provider-escaped-{stream}"));
        let pid_file = rust.home.join("escaped-output-pid");
        let helper = rust.escaped_output_helper();
        let mut command = rust.command();
        command
            .env("DOT_TEST_PROVIDER_ESCAPE_OUTPUT", "1")
            .env("DOT_TEST_PROVIDER_ESCAPE_STREAM", stream)
            .env("DOT_TEST_PROVIDER_ESCAPE_HELPER", helper)
            .env("DOT_TEST_PROVIDER_ESCAPE_PID", &pid_file);
        #[cfg(target_os = "macos")]
        command.env("DOT_TEST_PROVIDER_ESCAPE_LIFETIME", "3");
        let mut child = spawn_test_session(command);
        let Some(pid) = wait_for_pid(&pid_file, 10) else {
            panic!("escaped {stream} holder did not publish its pid");
        };
        let mut escaped = EscapedProcess::new(pid);
        assert_eq!(
            process_session(pid),
            Some(pid),
            "fixture did not escape SID"
        );
        assert!(
            process_running_pid(pid),
            "escaped {stream} holder exited early"
        );
        let completed = child.wait_bounded(std::time::Duration::from_secs(5));
        // Revalidate the fixture-owned session identity before negative-PID
        // delivery; a stale PID must never authorize signaling another group.
        let escaped_live = escaped.live_in_owned_session();
        let stopped = escaped.stop();
        assert!(completed, "Dot waited for escaped {stream} EOF");
        let output = child.reap_with_output().expect("provider output");

        assert!(
            escaped_live,
            "Dot terminated the escaped {stream} holder outside its owned session"
        );
        assert!(stopped, "escaped {stream} holder survived test cleanup");
        assert_cli(&output, 0, CHECKED, b"");
    }
}

#[test]
fn provider_exit_bounds_an_escaped_continuous_writer() {
    let rust = Fixture::new("shdeps-provider-escaped-writer");
    let pid_file = rust.home.join("escaped-writer-pid");
    let release = rust.home.join("escaped-writer-release");
    let helper = rust.escaped_output_helper();
    let mut command = rust.command();
    command
        .env("DOT_TEST_PROVIDER_ESCAPE_OUTPUT", "1")
        .env("DOT_TEST_PROVIDER_ESCAPE_STREAM", "stdout")
        .env("DOT_TEST_PROVIDER_ESCAPE_FLOOD", "stdout")
        .env("DOT_TEST_PROVIDER_ESCAPE_HELPER", helper)
        .env("DOT_TEST_PROVIDER_ESCAPE_PID", &pid_file)
        .env("DOT_TEST_PROVIDER_ESCAPE_RELEASE", &release);
    #[cfg(target_os = "macos")]
    command.env("DOT_TEST_PROVIDER_ESCAPE_LIFETIME", "3");
    let mut child = spawn_test_session(command);
    let Some(pid) = wait_for_pid(&pid_file, 10) else {
        panic!("escaped writer did not publish its pid");
    };
    let mut escaped = EscapedProcess::new(pid);
    std::fs::write(&release, b"ready\n").expect("release escaped writer");
    assert!(
        escaped.live_in_owned_session(),
        "escaped writer exited before Dot observed it"
    );
    let completed = child.wait_bounded(std::time::Duration::from_secs(5));
    let writer_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !escaped.observe_stopped() && std::time::Instant::now() < writer_deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let writer_exited = escaped.observe_stopped();
    let helper_stopped = escaped.stop();

    assert!(completed, "escaped continuous writer kept Dot running");
    let output = child.reap_with_output().expect("provider output");
    assert!(
        writer_exited,
        "escaped writer did not observe capture closure"
    );
    assert!(
        helper_stopped,
        "escaped continuous writer survived pipe closure"
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "escaped continuous provider output was accepted"
    );
    assert!(
        output.stdout.len() <= 2 * 1024 * 1024 && output.stderr.len() <= 2 * 1024 * 1024,
        "escaped writer exceeded the aggregate capture bound"
    );
    assert!(
        !output
            .stdout
            .windows(b"[3/4] Configs".len())
            .any(|window| window == b"[3/4] Configs"),
        "update advanced after rejecting escaped provider output"
    );
}

// How long Dot may take to finish once the escaped preparation holder is up.
// Dot's owned-session teardown chains a TERM grace, KILL verification and
// completion snapshots whose process-table walks stretch on a loaded host, so
// the bound must sit well above that. The holder outlives it by a wide margin
// (`PREPARATION_HOLDER_LIFETIME`): a Dot that waited for the holder to exit
// on its own instead of reaping it still misses the bound.
const PREPARATION_TEARDOWN_BOUND: std::time::Duration = std::time::Duration::from_secs(30);
const PREPARATION_HOLDER_LIFETIME: &str = "120";

/// Creates the escaped holder's stop file when dropped.
struct StopFileOnDrop(PathBuf);

impl Drop for StopFileOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, b"stop");
    }
}

fn assert_preparation_handles_escaped_stderr(stage: &str) {
    let rust = Fixture::new(&format!("shdeps-{stage}-escaped-stderr"));
    let pid_file = rust.home.join("escaped-preparation-stderr-pid");
    let stop_file = rust.home.join("escaped-preparation-stderr-stop");
    let helper = rust.escaped_output_helper();
    let mut command = rust.command();
    command
        .env("DOT_TEST_PROVIDER_ESCAPE_HELPER", helper)
        .env("DOT_TEST_PROVIDER_ESCAPE_PID", &pid_file)
        .env("DOT_TEST_PROVIDER_ESCAPE_STOP", &stop_file)
        .env(
            "DOT_TEST_PROVIDER_ESCAPE_LIFETIME",
            PREPARATION_HOLDER_LIFETIME,
        );
    match stage {
        "bootstrap" => {
            command.env("DOT_TEST_PROVIDER_BOOTSTRAP_ESCAPE_STDERR", "1");
        }
        "download" => {
            command
                .env_remove("SHDEPS_LIB")
                .env("SHDEPS_DIR", rust.home.join("missing-provider"))
                .env("SHDEPS_GIT_DEV_DIR", rust.home.join("missing-development"))
                .env("PATH", rust.escaped_curl_path())
                .env("DOT_TEST_CURL_RECORD", rust.home.join("curl-record"));
        }
        _ => panic!("unknown preparation stage"),
    }
    let mut child = spawn_test_session(command);
    let (mut stdout_reader, mut stderr_reader) = child.take_output_readers();
    let (output_sender, output_receiver) = std::sync::mpsc::channel();
    let stdout_sender = output_sender.clone();
    std::thread::spawn(move || {
        use std::io::Read as _;
        let mut bytes = Vec::new();
        let result = stdout_reader.read_to_end(&mut bytes).map(|_| bytes);
        let _ = stdout_sender.send((true, result));
    });
    std::thread::spawn(move || {
        use std::io::Read as _;
        let mut bytes = Vec::new();
        let result = stderr_reader.read_to_end(&mut bytes).map(|_| bytes);
        let _ = output_sender.send((false, result));
    });
    let Some(pid) = wait_for_pid(&pid_file, 10) else {
        panic!("escaped {stage} stderr holder did not publish its pid");
    };
    let mut escaped = EscapedProcess::new(pid);
    // Declared after `escaped` so it drops first: if an assertion panics
    // before the explicit request below, the holder is still asked to leave
    // before `EscapedProcess::drop` waits for it, instead of lingering for
    // its whole lifetime where nothing may signal it.
    let _stop_on_unwind = StopFileOnDrop(stop_file.clone());
    assert_eq!(
        process_session(pid),
        Some(pid),
        "fixture did not escape SID"
    );
    let process_completed = child.wait_bounded(PREPARATION_TEARDOWN_BOUND);
    let mut stdout = None;
    let mut stderr = None;
    let output_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while (stdout.is_none() || stderr.is_none()) && std::time::Instant::now() < output_deadline {
        let remaining = output_deadline.saturating_duration_since(std::time::Instant::now());
        let Ok((is_stdout, bytes)) = output_receiver.recv_timeout(remaining) else {
            break;
        };
        if is_stdout {
            stdout = Some(bytes.expect("read provider stdout"));
        } else {
            stderr = Some(bytes.expect("read provider stderr"));
        }
    }
    let output_completed = stdout.is_some() && stderr.is_some();
    assert!(
        process_completed,
        "Dot did not finish after escaped {stage} stderr holder"
    );
    let escaped_live = escaped.live_in_owned_session();
    // Portable cleanup leaves the holder running by design and the test
    // process cannot signal it without stable authority, so it is asked to
    // exit instead; on Linux Dot has already reaped it.
    std::fs::write(&stop_file, b"stop").expect("ask escaped holder to exit");
    let stopped = escaped.stop();
    while stdout.is_none() || stderr.is_none() {
        let (is_stdout, bytes) = output_receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("provider output remained blocked after cleanup");
        if is_stdout {
            stdout = Some(bytes.expect("read provider stdout"));
        } else {
            stderr = Some(bytes.expect("read provider stderr"));
        }
    }
    let output = Output {
        status: child.reap().expect("provider exit"),
        stdout: stdout.expect("provider stdout"),
        stderr: stderr.expect("provider stderr"),
    };

    assert!(
        output_completed,
        "Dot left its external output pipe open after bounded {stage} cleanup"
    );
    #[cfg(any(target_os = "linux", target_os = "android"))]
    assert!(
        !escaped_live,
        "Dot left its attributed escaped {stage} stderr holder running"
    );
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    assert!(
        escaped_live,
        "portable cleanup signaled an escaped {stage} stderr holder without stable authority"
    );
    assert!(
        stopped,
        "escaped {stage} stderr holder survived test cleanup"
    );
    #[cfg(any(target_os = "linux", target_os = "android"))]
    assert_eq!(
        output.status.code(),
        Some(0),
        "owned escaped {stage} cleanup failed: stdout={:?} stderr={:?}",
        output.stdout,
        output.stderr
    );
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    assert_eq!(
        output.status.code(),
        Some(125),
        "portable escaped {stage} cleanup did not fail closed: stdout={:?} stderr={:?}",
        output.stdout,
        output.stderr
    );
}

#[test]
fn provider_bootstrap_fails_closed_for_escaped_stderr() {
    assert_preparation_handles_escaped_stderr("bootstrap");
}

#[test]
fn provider_download_fails_closed_for_escaped_stderr() {
    assert_preparation_handles_escaped_stderr("download");
}

// The preparation tests rely on this on platforms where neither Dot nor the
// test may signal the escaped holder (macOS): with a lifetime far beyond the
// test, the holder must still leave promptly once its stop file appears.
#[test]
fn escaped_output_holder_exits_when_asked_to_stop() {
    let rust = Fixture::new("escaped-holder-stop");
    let pid_file = rust.home.join("escaped-holder-pid");
    let stop_file = rust.home.join("escaped-holder-stop");
    // Run the interpreter directly so `holder` is the holder itself: through
    // the shebang a launcher could fork it, and killing or polling the
    // launcher would miss the setsid'd holder.
    let mut holder = Command::new(fixture_python())
        .arg(rust.escaped_output_helper())
        .env("DOT_TEST_PROVIDER_ESCAPE_PID", &pid_file)
        .env("DOT_TEST_PROVIDER_ESCAPE_STOP", &stop_file)
        .env(
            "DOT_TEST_PROVIDER_ESCAPE_LIFETIME",
            PREPARATION_HOLDER_LIFETIME,
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn escaped holder");
    let published = wait_for_pid(&pid_file, 10);
    if published.is_none() {
        let _ = holder.kill();
        let _ = holder.wait();
        panic!("escaped holder did not publish its pid");
    }
    assert_eq!(
        holder.try_wait().expect("poll escaped holder"),
        None,
        "escaped holder exited before it was asked to"
    );

    std::fs::write(&stop_file, b"stop").expect("ask escaped holder to exit");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = holder.try_wait().expect("poll escaped holder") {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    if status.is_none() {
        let _ = holder.kill();
        let _ = holder.wait();
    }
    assert!(
        status.is_some_and(|status| status.success()),
        "escaped holder ignored its stop file: {status:?}"
    );
}

#[test]
fn escaped_unicode_provider_event_is_literal_with_and_without_jq() {
    for (name, jq, expected) in [
        ("with-jq", true, b"caf\xc3\xa9".as_slice()),
        ("without-jq", false, b"caf\\u00e9".as_slice()),
    ] {
        let rust = Fixture::new(&format!("shdeps-provider-unicode-{name}"));
        let run = |fixture: &Fixture| {
            let path = if jq {
                fixture.jq_path()
            } else {
                fixture.closed_tool_path()
            };
            fixture
                .command()
                .env("PATH", path)
                .env("DOT_TEST_PROVIDER_ESCAPED_EVENT", "1")
                .output()
                .expect("escaped provider event")
        };
        let rust_output = run(&rust);
        let mut stdout = b"[1/4] Overlays   running  checking overlay links                         Ns\n[1/4] Overlays   ok       0 overlays current                             Ns\n[2/4] Tools      running  checking configured dependencies               Ns\n[2/4] Tools      changed  1 changed                                      Ns\n  changed  Cargo: 1 changed\n  changed  ".to_vec();
        stdout.extend_from_slice(expected);
        stdout.extend_from_slice(if jq {
            b"                        installed\n[3/4] Configs    running  checking config hooks                          Ns\n[3/4] Configs    ok       no config hooks                                Ns\n[4/4] Cleanup    running  normalizing worktree                           Ns\n[4/4] Cleanup    ok       no base repo                                   Ns\nDone in Ns. Reload your shell: source ~/.bashrc\n"
        } else {
            b"                    installed\n[3/4] Configs    running  checking config hooks                          Ns\n[3/4] Configs    ok       no config hooks                                Ns\n[4/4] Cleanup    running  normalizing worktree                           Ns\n[4/4] Cleanup    ok       no base repo                                   Ns\nDone in Ns. Reload your shell: source ~/.bashrc\n"
        });
        assert_cli(&rust_output, 0, &stdout, b"");
    }
}

#[test]
fn escaped_quote_provider_detail_pins_fallback_parser_limit() {
    let rust = Fixture::new("shdeps-provider-escaped-quote");
    let run = |fixture: &Fixture| {
        fixture
            .command()
            .env("PATH", fixture.closed_tool_path())
            .env("DOT_TEST_PROVIDER_ESCAPED_QUOTE_DETAIL", "1")
            .output()
            .expect("escaped quote provider event")
    };
    let rust_output = run(&rust);
    // The bootstrap sed parser captures through the slash before the quote,
    // then its `[^\"]*` expression stops. Pin that observable limitation.
    let expected = b"[1/4] Overlays   running  checking overlay links                         Ns\n[1/4] Overlays   ok       0 overlays current                             Ns\n[2/4] Tools      running  checking configured dependencies               Ns\n[2/4] Tools      changed  1 changed                                      Ns\n  changed  Cargo: 1 changed\n  changed  ripgrep                      said \\\n[3/4] Configs    running  checking config hooks                          Ns\n[3/4] Configs    ok       no config hooks                                Ns\n[4/4] Cleanup    running  normalizing worktree                           Ns\n[4/4] Cleanup    ok       no base repo                                   Ns\nDone in Ns. Reload your shell: source ~/.bashrc\n";
    assert_cli(&rust_output, 0, expected, b"");
}

#[test]
fn failed_reviewed_download_reports_and_stops_after_three_attempts() {
    let rust = Fixture::new("shdeps-provider-download-fail");
    let run = |fixture: &Fixture| {
        let mut command = fixture.command();
        command
            .env_remove("SHDEPS_LIB")
            .env("SHDEPS_DIR", fixture.home.join("missing-managed"))
            .env("SHDEPS_GIT_DEV_DIR", fixture.home.join("missing-dev"))
            .env("PATH", fixture.failing_curl_path())
            .env("DOT_TEST_CURL_RECORD", fixture.home.join("curl-record"))
            .env("_DOT_SHDEPS_DOWNLOAD_RETRY_DELAY_SECONDS", "0");
        command.output().expect("failed download update")
    };
    let rust_output = run(&rust);
    assert_cli(
        &rust_output,
        1,
        UNAVAILABLE,
        b"  warning: Shdeps bootstrap download failed\n  warning: failed to fetch the reviewed Shdeps bootstrap\n",
    );
    assert_eq!(
        std::fs::read(rust.home.join("curl-record")).expect("native attempts"),
        b"attempt\nattempt\nattempt\n"
    );
}

#[test]
fn failed_reviewed_download_preserves_each_attempt_diagnostic() {
    let rust = Fixture::new("shdeps-provider-download-diagnostics");
    let output = rust
        .command()
        .env_remove("SHDEPS_LIB")
        .env("SHDEPS_DIR", rust.home.join("missing-managed"))
        .env("SHDEPS_GIT_DEV_DIR", rust.home.join("missing-dev"))
        .env("PATH", rust.failing_curl_path())
        .env("DOT_TEST_CURL_RECORD", rust.home.join("curl-record"))
        .env("DOT_TEST_CURL_DIAGNOSTIC", "1")
        .env("_DOT_SHDEPS_DOWNLOAD_RETRY_DELAY_SECONDS", "0")
        .output()
        .expect("failed download update");

    assert_cli(
        &output,
        1,
        UNAVAILABLE,
        b"curl diagnostic\ncurl diagnostic\ncurl diagnostic\n  warning: Shdeps bootstrap download failed\n  warning: failed to fetch the reviewed Shdeps bootstrap\n",
    );
}

#[test]
fn download_failures_that_waiting_cannot_cure_end_after_three_tries() {
    let refused = |status: &str| format!("curl: (22) The requested URL returned error: {status}\n");
    let unreachable = "curl: (56) CONNECT tunnel failed, response 503\n".to_owned();
    for (name, answers, patience, diagnostics) in [
        ("missing", "404", None, refused("404").repeat(3)),
        ("forbidden", "403", None, refused("403").repeat(3)),
        ("unreachable", "000", None, unreachable.repeat(3)),
        (
            "refused-then-missing",
            "503 503 404",
            None,
            refused("503").repeat(2) + &refused("404"),
        ),
        (
            "refused-then-unreachable",
            "429 503 000",
            None,
            refused("429") + &refused("503") + &unreachable,
        ),
        ("no-patience", "503", Some("0"), refused("503").repeat(3)),
    ] {
        let fixture = Fixture::new(&format!("shdeps-provider-download-{name}"));
        let mut command = fixture.answered_download(answers);
        if let Some(patience) = patience {
            command.env("_DOT_SHDEPS_DOWNLOAD_PATIENCE_SECONDS", patience);
        }
        let output = command.output().expect("failed download update");
        let expected = diagnostics
            + "  warning: Shdeps bootstrap download failed\n  warning: failed to fetch the reviewed Shdeps bootstrap\n";
        assert_cli(&output, 1, UNAVAILABLE, expected.as_bytes());
        assert_eq!(fixture.download_tries(), 3, "{name}");
        fixture.assert_no_download_temporaries(name);
    }
}

#[test]
fn refused_downloads_are_tried_again_after_a_pause() {
    const FAILED: &str = "  warning: Shdeps bootstrap download failed\n";
    const DIGEST: &str =
        "  warning: downloaded Shdeps bootstrap did not match the release digest\n";
    // Name, answers, extra seconds, exit code, expected tries, last warning.
    // The pauses are real, so the scenarios wait side by side.
    let scenarios = [
        ("recovers", "503 503 503 200", 12, 0, 4..=4, None),
        ("limited", "429 429 429 200", 12, 0, 4..=4, None),
        ("lasts", "503", 12, 1, 4..=5, Some(FAILED)),
        ("vanishes", "503 503 503 404", 12, 1, 4..=4, Some(FAILED)),
        ("corrupt", "503 503 503 corrupt", 12, 1, 4..=4, Some(DIGEST)),
        // Running out of the extra time must not abort the whole update.
        ("stalls", "503 503 503 stall", 12, 1, 4..=4, Some(FAILED)),
    ];
    std::thread::scope(|scope| {
        for (name, answers, patience, status, tries, warning) in scenarios {
            scope.spawn(move || {
                let fixture = Fixture::new(&format!("shdeps-provider-refused-{name}"));
                let started = std::time::Instant::now();
                let output = fixture
                    .answered_download(answers)
                    .env(
                        "_DOT_SHDEPS_DOWNLOAD_PATIENCE_SECONDS",
                        patience.to_string(),
                    )
                    .output()
                    .expect("refused download update");
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(status), "{name}: {stderr}");
                let notice = format!(
                    "  warning: GitHub answered HTTP {}; trying again for up to {patience}s\n",
                    &answers[..3]
                );
                assert_eq!(stderr.matches(&notice).count(), 1, "{name}: {stderr}");
                assert_eq!(
                    stderr.matches("trying again").count(),
                    1,
                    "{name}: {stderr}"
                );
                assert!(!stderr.contains("timed out"), "{name}: {stderr}");
                if let Some(warning) = warning {
                    assert!(stderr.contains(warning), "{name}: {stderr}");
                    assert_eq!(normalize_elapsed(&output.stdout), UNAVAILABLE, "{name}");
                }
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(!stdout.contains("dot-http-status"), "{name}: {stdout}");
                assert!(
                    tries.contains(&fixture.download_tries()),
                    "{name}: {} tries",
                    fixture.download_tries()
                );
                assert!(
                    started.elapsed() >= std::time::Duration::from_secs(5),
                    "{name} did not pause"
                );
                assert_eq!(
                    fixture.home.join("provider-record").exists(),
                    status == 0,
                    "{name}: provider run"
                );
                fixture.assert_no_download_temporaries(name);
            });
        }
    });
}

#[test]
fn signal_cancels_the_pause_after_a_refused_download() {
    let fixture = Fixture::new("shdeps-provider-signal-refused");
    let stderr_path = fixture.home.join("refused-stderr");
    let mut command = fixture.answered_download("503");
    command.stderr(Stdio::from(
        std::fs::File::create(&stderr_path).expect("stderr file"),
    ));
    let mut child = spawn_test_session(command);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let read_stderr = || std::fs::read_to_string(&stderr_path).unwrap_or_default();
    while !read_stderr().contains("GitHub answered HTTP 503; trying again for up to 60s\n") {
        assert!(
            std::time::Instant::now() < deadline,
            "Dot did not announce its wait: {}",
            read_stderr()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // The retained, unreaped child keeps this positive PID from being reused.
    assert_eq!(unsafe { libc::kill(child.id(), libc::SIGINT) }, 0);
    let completed = child.wait_bounded(std::time::Duration::from_secs(4));
    assert!(completed, "Dot did not promptly cancel the pause");
    let output = child.reap_with_output().expect("cancelled download output");
    assert_eq!(output.status.code(), Some(130), "{}", read_stderr());
    assert_eq!(fixture.download_tries(), 3);
    fixture.assert_no_download_temporaries("cancellation");
}

/// An update command with `DOT_SHDEPS_PRUNE` set (`None` leaves it unset to
/// exercise the default).
fn pruning(fixture: &Fixture, mode: Option<&str>) -> Command {
    let mut command = fixture.command();
    if let Some(mode) = mode {
        command.env("DOT_SHDEPS_PRUNE", mode);
    }
    command
}

/// Recorded `shdeps prune` invocations, or `None` when prune never ran.
fn prune_record(fixture: &Fixture) -> Option<String> {
    std::fs::read_to_string(fixture.home.join("prune-record")).ok()
}

/// The single expected prune invocation: non-interactive `-y`, run as a
/// nested provider call against Dot's resolved Shdeps config directory.
fn expected_prune_record(fixture: &Fixture, quiet: bool) -> String {
    format!(
        "args=-y quiet={} nested=1 conf={} prune_env=unset force=0\n",
        if quiet { 1 } else { 0 },
        fixture.home.join(".config/shdeps").display()
    )
}

const PRUNED_AFTER_TOOLS_FAILURE: &[u8] =
    b"[1/5] Overlays   running  checking overlay links                         Ns\n\
[1/5] Overlays   ok       0 overlays current                             Ns\n\
[2/5] Tools      running  checking configured dependencies               Ns\n\
[2/5] Tools      failed   1 failed                                       Ns\n\
\x20\x20failed   Cargo: 1 failed, 12ms\n\
\x20\x20failed   ripgrep                      network unavailable\n\
[3/5] Prune      running  pruning orphaned dependencies                  Ns\n\
[3/5] Prune      ok       orphaned dependencies checked                  Ns\n\
\x20\x20\x20\x20old-tool removed\n\
[4/5] Configs    running  checking config hooks                          Ns\n\
[4/5] Configs    ok       no config hooks                                Ns\n\
[5/5] Cleanup    running  normalizing worktree                           Ns\n\
[5/5] Cleanup    ok       no base repo                                   Ns\n\
Done with errors in Ns. Reload your shell: source ~/.bashrc\n";

#[test]
fn prune_runs_after_a_tools_failure_when_sync_and_links_succeeded() {
    // A persistently failing dependency or post hook must not also stop
    // orphan cleanup: the generation converged, so its config is trusted.
    let fixture = Fixture::new("shdeps-prune-after-tools-failure");
    let output = pruning(&fixture, Some("always"))
        .env("DOT_TEST_PROVIDER_FAIL", "1")
        .output()
        .expect("update with failing tools");
    assert_cli(&output, 1, PRUNED_AFTER_TOOLS_FAILURE, b"");
    assert_eq!(
        prune_record(&fixture),
        Some(expected_prune_record(&fixture, false))
    );
}

/// The Tools stage of a forced update asks how every dependency is installed.
/// Prune follows at once and must read those answers instead of asking again,
/// unless the caller itself exports the provider's own force.
#[test]
fn forced_update_does_not_force_its_prune() {
    let fixture = Fixture::new("shdeps-prune-forced-update");
    let run = |ambient: Option<&str>| {
        let _ = std::fs::remove_file(fixture.home.join("prune-record"));
        let mut command = pruning(&fixture, Some("always"));
        command.arg("--force");
        if let Some(value) = ambient {
            command.env("SHDEPS_FORCE", value);
        }
        let output = command.output().expect("forced update");
        assert!(output.status.success(), "{output:?}");
        prune_record(&fixture).expect("prune ran")
    };
    let expected = expected_prune_record(&fixture, false);
    assert_eq!(run(None), expected);
    assert_eq!(run(Some("0")), expected);
    assert_eq!(run(Some("1")), expected.replace("force=0", "force=1"));
}

#[test]
fn cron_prune_mode_prunes_only_cron_updates() {
    let fixture = Fixture::new("shdeps-prune-cron-mode");
    // A manual update keeps today's five-stage output and never prunes,
    // even when quieted through the environment instead of `--cron`.
    let manual = pruning(&fixture, Some("cron"))
        .output()
        .expect("manual update");
    assert_cli(&manual, 0, CHANGED, b"");
    let quiet = pruning(&fixture, Some("cron"))
        .env("DOT_QUIET", "1")
        .output()
        .expect("quiet manual update");
    assert_cli(&quiet, 0, b"", b"");
    assert_eq!(prune_record(&fixture), None);

    // The cron run prunes silently: removal rows are dropped like the old
    // `shdeps prune -y > /dev/null` entry.
    let cron = pruning(&fixture, Some("cron"))
        .arg("--cron")
        .output()
        .expect("cron update");
    assert_cli(&cron, 0, b"", b"");
    assert_eq!(
        prune_record(&fixture),
        Some(expected_prune_record(&fixture, true))
    );
}

#[test]
fn unset_prune_mode_prunes_cron_updates() {
    // The default is `cron`: an unattended run prunes without the operator
    // having to opt in. Empty reads like unset (`${VAR:-}` convention).
    for mode in [None, Some("")] {
        let fixture = Fixture::new("shdeps-prune-default-cron");
        let cron = pruning(&fixture, mode)
            .arg("--cron")
            .output()
            .expect("cron update");
        assert_cli(&cron, 0, b"", b"");
        assert_eq!(
            prune_record(&fixture),
            Some(expected_prune_record(&fixture, true)),
            "mode {mode:?}"
        );
    }
}

#[test]
fn unset_prune_mode_never_prunes_manual_or_quiet_updates() {
    // Only `--cron` selects the default prune: a hand run keeps today's
    // five-stage output, and quieting it (flag or environment) changes
    // output, never what the update does.
    let fixture = Fixture::new("shdeps-prune-default-manual");
    let manual = pruning(&fixture, None).output().expect("manual update");
    assert_cli(&manual, 0, CHANGED, b"");
    let quiet_flag = pruning(&fixture, None)
        .arg("--quiet")
        .output()
        .expect("--quiet update");
    assert_cli(&quiet_flag, 0, b"", b"");
    let quiet_env = pruning(&fixture, None)
        .env("DOT_QUIET", "1")
        .output()
        .expect("DOT_QUIET update");
    assert_cli(&quiet_env, 0, b"", b"");
    assert_eq!(prune_record(&fixture), None);
}

#[test]
fn never_prune_mode_opts_out_of_cron_prune() {
    let fixture = Fixture::new("shdeps-prune-never");
    let cron = pruning(&fixture, Some("never"))
        .arg("--cron")
        .output()
        .expect("cron update");
    assert_cli(&cron, 0, b"", b"");
    let manual = pruning(&fixture, Some("never"))
        .output()
        .expect("manual update");
    assert_cli(&manual, 0, CHANGED, b"");
    assert_eq!(prune_record(&fixture), None);
}

#[test]
fn unknown_prune_env_value_disables_cron_prune() {
    // A typo must never enable deletion: an unrecognized value reads as
    // `never`, not as the unset default, so it also turns cron prune off.
    // The warning still reaches cron's stderr.
    let fixture = Fixture::new("shdeps-prune-env-unknown-cron");
    let cron = pruning(&fixture, Some("weekly"))
        .arg("--cron")
        .output()
        .expect("cron update with unknown prune mode");
    assert_cli(
        &cron,
        0,
        b"",
        b"  warning: ignoring DOT_SHDEPS_PRUNE=weekly; expected never, cron, or always\n",
    );
    assert_eq!(prune_record(&fixture), None);
}

#[test]
fn prune_failure_is_a_stage_failure_that_does_not_abort_later_stages() {
    // Configs and Cleanup still run after the failed Prune stage.
    let fixture = Fixture::new("shdeps-prune-failure");
    let output = pruning(&fixture, Some("always"))
        .env("DOT_TEST_PROVIDER_PRUNE_EXIT", "1")
        .env(
            "DOT_TEST_PROVIDER_PRUNE_WARNING",
            "old-tool uninstall hook failed",
        )
        .output()
        .expect("update with failing prune");
    let expected = b"[1/5] Overlays   running  checking overlay links                         Ns\n\
[1/5] Overlays   ok       0 overlays current                             Ns\n\
[2/5] Tools      running  checking configured dependencies               Ns\n\
[2/5] Tools      changed  1 changed                                      Ns\n\
\x20\x20changed  Cargo: 1 changed\n\
\x20\x20changed  ripgrep                      installed\n\
[3/5] Prune      running  pruning orphaned dependencies                  Ns\n\
[3/5] Prune      failed   dependency prune failed (exit 1)               Ns\n\
\x20\x20\x20\x20old-tool removed\n\
[4/5] Configs    running  checking config hooks                          Ns\n\
[4/5] Configs    ok       no config hooks                                Ns\n\
[5/5] Cleanup    running  normalizing worktree                           Ns\n\
[5/5] Cleanup    ok       no base repo                                   Ns\n\
Done with errors in Ns. Reload your shell: source ~/.bashrc\n";
    assert_cli(
        &output,
        1,
        expected,
        b"  warning: old-tool uninstall hook failed\n",
    );

    // Cron stays silent on stdout but surfaces the provider's warning and
    // one failure line, and the run still reports failure.
    let cron = pruning(&fixture, Some("always"))
        .arg("--cron")
        .env("DOT_TEST_PROVIDER_PRUNE_EXIT", "1")
        .env(
            "DOT_TEST_PROVIDER_PRUNE_WARNING",
            "old-tool uninstall hook failed",
        )
        .output()
        .expect("cron update with failing prune");
    assert_cli(
        &cron,
        1,
        b"",
        b"  warning: old-tool uninstall hook failed\n  warning: shdeps prune failed (exit 1)\n",
    );
    // Sync, links, and configs converged, so a failed cron prune records a
    // degraded outcome naming the stage and stamps convergence, while the
    // last-success stamp (fully clean runs only) stays unrefreshed.
    assert_eq!(
        last_cron_outcome(&fixture),
        ["degraded", "update", "prune:shdeps prune"]
    );
    assert_eq!(converged_stages(&fixture), Some("prune".to_string()));
    assert!(!dot::update_status::last_success_path(&fixture.state).exists());
    assert_eq!(
        last_failure_items(&fixture),
        owned(&[(
            "prune",
            "shdeps prune",
            "warning: old-tool uninstall hook failed"
        )])
    );
}

/// Fields after the epoch of the newest cron outcome line.
fn last_cron_outcome(fixture: &Fixture) -> Vec<String> {
    let log = std::fs::read_to_string(dot::update_status::update_log_path(&fixture.state))
        .expect("cron outcome log");
    let last = log.lines().last().expect("one cron outcome");
    // The detail keeps its spaces: item names can hold them.
    last.splitn(4, ' ').skip(1).map(str::to_string).collect()
}

/// The failing-stage list in the convergence stamp (empty for a clean run),
/// or `None` when no cron run converged. Read by raw path so the test pins
/// the on-disk layout that `dot doctor` of any version reads.
fn converged_stages(fixture: &Fixture) -> Option<String> {
    let body = std::fs::read_to_string(fixture.state.join("dot/update.last-converged")).ok()?;
    let mut fields = body.trim_end_matches('\n').splitn(2, ' ');
    let epoch: i64 = fields.next()?.parse().expect("convergence epoch");
    assert!(epoch > 1_700_000_000, "convergence epoch sane: {body:?}");
    Some(fields.next().unwrap_or("").to_string())
}

#[test]
fn cron_tools_failure_is_degraded_and_a_clean_run_clears_it() {
    // A persistently failing dependency or post hook must not make a host
    // that keeps converging look frozen: the outcome names the stage.
    let fixture = Fixture::new("shdeps-cron-degraded-tools");
    let degraded = fixture
        .command()
        .arg("--cron")
        .env("DOT_TEST_PROVIDER_FAIL", "1")
        .output()
        .expect("cron update with failing tools");
    // Exit status is unchanged: a degraded run still fails.
    assert_eq!(degraded.status.code(), Some(1), "{degraded:?}");
    assert_eq!(
        last_cron_outcome(&fixture),
        ["degraded", "update", "tools:ripgrep"]
    );
    assert_eq!(converged_stages(&fixture), Some("tools".to_string()));
    assert!(!dot::update_status::last_success_path(&fixture.state).exists());
    // The failed provider item is the recorded cause.
    assert_eq!(
        last_failure_items(&fixture),
        owned(&[("tools", "ripgrep", "network unavailable")])
    );

    // Recovery stamps both files and clears the failing-stage list.
    let clean = fixture
        .command()
        .arg("--cron")
        .output()
        .expect("clean cron update");
    assert_cli(&clean, 0, b"", b"");
    assert_eq!(last_cron_outcome(&fixture), ["ok", "update"]);
    assert_eq!(converged_stages(&fixture), Some(String::new()));
    assert!(dot::update_status::last_success_path(&fixture.state).exists());
    // A clean run removes the cause: it explains nothing any more, and it
    // may hold a line of provider output.
    assert!(!dot::update_status::last_failure_path(&fixture.state).exists());
}

/// The `(stage, name, detail)` items of `update.last-failure`, after
/// checking that its header describes the last run.
fn last_failure_items(fixture: &Fixture) -> Vec<(String, String, String)> {
    let last = dot::update_status::read_last_run(&fixture.state).expect("last run");
    let failure = dot::update_status::read_last_failure(&fixture.state).expect("last failure");
    assert!(failure.describes(&last), "{failure:?} vs {last:?}");
    failure
        .items
        .into_iter()
        .map(|item| (item.stage, item.name, item.detail))
        .collect()
}

/// Owned copies of expected `(stage, name, detail)` items.
fn owned(items: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
    items
        .iter()
        .map(|(stage, name, detail)| (stage.to_string(), name.to_string(), detail.to_string()))
        .collect()
}

#[test]
fn a_fatal_provider_error_is_recorded_from_its_last_stderr_line() {
    // A provider that stops on its own error (a blocked method transition)
    // reports no item, only an error on stderr. That line is the cause;
    // without it the record could only say that Tools failed.
    let fixture = Fixture::new("shdeps-fatal-cause");
    let error = "error: ambiguous interrupted method transition for watchexec/watchexec no longer matches configuration";
    let output = fixture
        .command()
        .arg("--cron")
        .env("DOT_TEST_PROVIDER_FATAL", error)
        .output()
        .expect("cron update with a fatal provider error");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    // The error still reaches cron's stderr unchanged.
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(error),
        "{output:?}"
    );
    assert_eq!(
        last_cron_outcome(&fixture),
        ["degraded", "update", "tools:shdeps"]
    );
    assert_eq!(
        last_failure_items(&fixture),
        owned(&[("tools", "shdeps", error)])
    );
}

/// Fields after the epoch of the any-trigger last-run stamp, read by raw
/// path so the test pins the on-disk layout `dot doctor` reads.
fn last_run_fields(fixture: &Fixture) -> Vec<String> {
    let body =
        std::fs::read_to_string(fixture.state.join("dot/update.last-run")).expect("last run");
    let line = body.strip_suffix('\n').expect("one terminated line");
    let mut fields = line.split(' ');
    let epoch: i64 = fields
        .next()
        .expect("epoch")
        .parse()
        .expect("numeric epoch");
    assert!(epoch > 1_700_000_000, "last-run epoch sane: {body:?}");
    fields.map(str::to_string).collect()
}

#[test]
fn every_update_records_its_last_run_outcome() {
    // M8: hand-run updates left no outcome behind, so a host updated only by
    // hand read "unknown" in doctor forever.
    let fixture = Fixture::new("shdeps-last-run");
    let degraded = fixture
        .command()
        .env("DOT_TEST_PROVIDER_FAIL", "1")
        .output()
        .expect("manual update with failing tools");
    assert_eq!(degraded.status.code(), Some(1), "{degraded:?}");
    assert_eq!(last_run_fields(&fixture), ["degraded", "manual", "tools"]);
    // A hand-run update writes nothing else: the cron log and stamps keep
    // measuring cron-slot health only.
    assert!(!dot::update_status::update_log_path(&fixture.state).exists());
    assert!(!dot::update_status::last_success_path(&fixture.state).exists());
    assert!(!dot::update_status::last_converged_path(&fixture.state).exists());

    let clean = fixture.command().output().expect("clean manual update");
    assert_eq!(clean.status.code(), Some(0), "{clean:?}");
    assert_eq!(last_run_fields(&fixture), ["ok", "manual"]);

    let cron = fixture
        .command()
        .arg("--cron")
        .output()
        .expect("clean cron update");
    assert_cli(&cron, 0, b"", b"");
    assert_eq!(last_run_fields(&fixture), ["ok", "cron"]);
    assert_eq!(last_cron_outcome(&fixture), ["ok", "update"]);
}

#[test]
fn a_hand_run_update_that_does_not_converge_records_a_plain_failure() {
    // A failing config hook means the run did not converge: `fail`, never
    // `degraded`, and no stages.
    let fixture = Fixture::new("shdeps-last-run-fail");
    let extensions = fixture.home.join("extensions");
    let merge_hooks = extensions.join("merge-hooks.d");
    std::fs::create_dir_all(&merge_hooks).expect("merge hooks");
    std::fs::write(
        fixture.home.join(".config/dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndependency_provider=shdeps\nshdeps_update_policy=pinned\n",
    )
    .expect("merge config");
    std::fs::write(merge_hooks.join("10-fail.sh"), b"merge() { return 3; }\n").expect("merge hook");
    for path in [&extensions, &merge_hooks] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("private extension directory");
    }
    let output = fixture
        .command()
        .env("DOT_TEST_PROVIDER_FAIL", "1")
        .output()
        .expect("manual update with failing tools and merge hook");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(last_run_fields(&fixture), ["fail", "manual"]);
    // Both causes are kept, in run order: the provider item, then the
    // failing hook's key (it printed nothing, so no detail).
    let items = last_failure_items(&fixture);
    let stages: Vec<(&str, &str)> = items
        .iter()
        .map(|(stage, name, _)| (stage.as_str(), name.as_str()))
        .collect();
    assert_eq!(
        stages,
        [("tools", "ripgrep"), ("configs", "10-fail")],
        "{items:?}"
    );
}

/// Seed a local bare base remote with one commit and return its path.
fn base_remote(fixture: &Fixture) -> PathBuf {
    let scratch = fixture._scratch.path();
    let seed = scratch.join("base-seed");
    std::fs::create_dir_all(&seed).expect("base seed");
    git(&seed, &["init", "-q"]);
    std::fs::write(seed.join(".testrc"), b"base\n").expect("base payload");
    git(&seed, &["add", "-A"]);
    git(
        &seed,
        &[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "seed",
        ],
    );
    git(&seed, &["branch", "-M", "main"]);
    let origin = scratch.join("base.git");
    let output = dot_test_support::git()
        .args(["clone", "-q", "--bare"])
        .arg(&seed)
        .arg(&origin)
        .stdin(Stdio::null())
        .output()
        .expect("clone bare base");
    assert!(output.status.success(), "clone bare base: {output:?}");
    git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    origin
}

/// `dot init --yes` against the local `origin`.
fn init_from(fixture: &Fixture, origin: &Path) -> Command {
    let mut command = fixture.command_for("init");
    command
        .arg("--yes")
        .arg(format!("file://{}", origin.display()));
    command
}

/// Give `fixture` a base checkout cloned by `dot init` from a local remote,
/// then remove the remote so every later base pull fails the way an
/// unreachable dotfiles remote does. The URL is unchanged, so client
/// identity still matches and only the pull fails.
fn with_unreachable_base(fixture: &Fixture) {
    let origin = base_remote(fixture);
    let init = init_from(fixture, &origin).output().expect("dot init");
    assert_eq!(init.status.code(), Some(0), "init: {init:?}");
    std::fs::rename(&origin, fixture._scratch.path().join("base.git.gone"))
        .expect("hide base remote");
    // Leave an empty directory in its place: the pull still fails, but the
    // recorded remote identity keeps resolving. macOS resolves a file remote
    // with BSD `realpath`, which refuses a missing path, so a vanished
    // remote would trip the init-identity guard before any pull.
    std::fs::create_dir(&origin).expect("empty base remote");
}

#[test]
fn cron_prune_is_skipped_after_a_quiet_base_pull_failure() {
    // DOT-1: prune trusts only a synchronized generation. Quiet mode used to
    // drop a failed base pull from the tally, so the cron run went on to run
    // Tools and prune against the stale checkout, then recorded `ok`.
    assert_base_pull_failure_skips_cron_prune("shdeps-prune-base-pull-failure", Some("cron"));
}

#[test]
fn default_cron_prune_is_skipped_after_a_quiet_base_pull_failure() {
    // The unset default prunes cron runs, but only behind the same
    // synchronized-generation gate as an explicit `cron`.
    assert_base_pull_failure_skips_cron_prune("shdeps-prune-default-base-pull-failure", None);
}

/// A cron update with prune `mode` whose base pull fails: exit 1, no Tools,
/// no prune, and a `fail` outcome that refreshes neither stamp.
fn assert_base_pull_failure_skips_cron_prune(name: &str, mode: Option<&str>) {
    let fixture = Fixture::new(name);
    with_unreachable_base(&fixture);
    // `init` ran the provider; only this run's calls matter.
    let _ = std::fs::remove_file(fixture.home.join("provider-record"));
    let cron = pruning(&fixture, mode)
        .arg("--cron")
        .output()
        .expect("cron update");
    assert_eq!(cron.status.code(), Some(1), "cron: {cron:?}");
    assert!(cron.stdout.is_empty(), "{cron:?}");
    assert_eq!(prune_record(&fixture), None);
    // Tools is skipped exactly as in a loud run, so the provider never ran.
    assert!(!fixture.home.join("provider-record").exists());
    // Carry the run's output into a failure here: macOS CI once saw exit 1
    // with no cron line at all, which the bare log read cannot explain.
    assert!(
        dot::update_status::update_log_path(&fixture.state).exists(),
        "no cron outcome recorded: {cron:?}"
    );
    let outcome = last_cron_outcome(&fixture).join(" ");
    assert!(
        outcome.starts_with("fail update repos:dotfiles (fatal: "),
        "{outcome}"
    );
    assert!(!dot::update_status::last_success_path(&fixture.state).exists());
    assert!(!dot::update_status::last_converged_path(&fixture.state).exists());
}

#[test]
fn init_ignores_the_prune_policy() {
    // Init convergence failure rolls back an installation, so a prune
    // (and its failure) must never run there, whatever the policy says.
    // Init has no `--cron`, so only `always` would reach prune if init
    // honored the policy; the unset default is checked alongside it.
    for mode in [None, Some("always")] {
        let fixture = Fixture::new("shdeps-prune-init");
        let origin = base_remote(&fixture);
        let mut init = init_from(&fixture, &origin);
        if let Some(mode) = mode {
            init.env("DOT_SHDEPS_PRUNE", mode);
        }
        let init = init.output().expect("dot init");
        assert_eq!(init.status.code(), Some(0), "init {mode:?}: {init:?}");
        // The provider converged the new installation, so the Tools stage
        // that prune follows did run.
        assert!(fixture.home.join("provider-record").exists(), "{mode:?}");
        assert_eq!(prune_record(&fixture), None, "mode {mode:?}");
    }
}

#[test]
fn cron_prune_that_shdeps_defers_with_a_warning_is_a_clean_run() {
    // Newer Shdeps defers a sudo-needing uninstall without a terminal: it
    // warns and exits 0. That is expected cron behavior, so the run is `ok`
    // (not degraded) and the warning still reaches cron's stderr.
    let fixture = Fixture::new("shdeps-cron-prune-deferred");
    let output = pruning(&fixture, Some("cron"))
        .arg("--cron")
        .env(
            "DOT_TEST_PROVIDER_PRUNE_WARNING",
            "old-tool uninstall needs sudo; deferred",
        )
        .output()
        .expect("cron update with a deferred uninstall");
    assert_cli(
        &output,
        0,
        b"",
        b"  warning: old-tool uninstall needs sudo; deferred\n",
    );
    assert_eq!(last_cron_outcome(&fixture), ["ok", "update"]);
    assert_eq!(converged_stages(&fixture), Some(String::new()));
}

#[test]
fn cron_tools_and_prune_failures_record_both_degraded_stages() {
    let fixture = Fixture::new("shdeps-cron-degraded-both");
    let output = pruning(&fixture, Some("cron"))
        .arg("--cron")
        .env("DOT_TEST_PROVIDER_FAIL", "1")
        .env("DOT_TEST_PROVIDER_PRUNE_EXIT", "1")
        .output()
        .expect("cron update with failing tools and prune");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        last_cron_outcome(&fixture),
        ["degraded", "update", "tools:ripgrep, prune:shdeps prune"]
    );
    assert_eq!(converged_stages(&fixture), Some("tools,prune".to_string()));
}

#[test]
fn cron_unavailable_shdeps_is_a_degraded_tools_stage() {
    // Dotfiles converged; only the dependency provider could not start.
    let fixture = Fixture::new("shdeps-cron-degraded-unavailable");
    let output = fixture
        .command()
        .arg("--cron")
        .env("DOT_TEST_PROVIDER_BOOTSTRAP_FAIL", "1")
        .output()
        .expect("cron update without shdeps");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        last_cron_outcome(&fixture),
        ["degraded", "update", "tools, provider:shdeps"]
    );
    assert_eq!(converged_stages(&fixture), Some("tools".to_string()));
    // The provider itself is the cause (doctor must not send the user to a
    // `shdeps` that could not even be prepared).
    let items = last_failure_items(&fixture);
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(
        (items[0].0.as_str(), items[0].1.as_str()),
        ("provider", "shdeps")
    );
}

#[test]
fn cron_tools_failure_with_a_failing_merge_hook_is_a_failed_outcome() {
    // Configs did not converge, so a Tools failure in the same run must not
    // be reported as merely degraded: `fail`, and no convergence stamp.
    let fixture = Fixture::new("shdeps-cron-tools-and-merge-failure");
    let extensions = fixture.home.join("extensions");
    let merge_hooks = extensions.join("merge-hooks.d");
    std::fs::create_dir_all(&merge_hooks).expect("merge hooks");
    std::fs::write(
        fixture.home.join(".config/dot/config"),
        b"version=1\nextension_api=1\nextensions_dir=$HOME/extensions\ndependency_provider=shdeps\nshdeps_update_policy=pinned\n",
    )
    .expect("merge config");
    std::fs::write(merge_hooks.join("10-fail.sh"), b"merge() { return 3; }\n").expect("merge hook");
    for path in [&extensions, &merge_hooks] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("private extension directory");
    }
    let output = fixture
        .command()
        .arg("--cron")
        .env("DOT_TEST_PROVIDER_FAIL", "1")
        .output()
        .expect("cron update with failing tools and merge hook");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        last_cron_outcome(&fixture),
        ["fail", "update", "tools:ripgrep, configs:10-fail"]
    );
    assert_eq!(converged_stages(&fixture), None);
}

#[test]
fn cron_sync_failure_stays_a_failed_outcome_without_convergence() {
    // A run that did not converge the dotfiles is a real failure: no
    // convergence stamp, `fail` outcome, even with prune enabled.
    let fixture = Fixture::new("shdeps-cron-sync-failure");
    let descriptors = fixture.home.join(".config/dot/overlays.d");
    std::fs::create_dir_all(&descriptors).expect("overlay descriptors");
    std::fs::write(
        descriptors.join("broken.conf"),
        format!(
            "url=file://{}\n",
            fixture.home.join("missing.git").display()
        ),
    )
    .expect("broken overlay descriptor");
    let output = pruning(&fixture, Some("cron"))
        .arg("--cron")
        .output()
        .expect("cron update with sync failure");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    // The overlay whose pull failed is named with the reason, not just the stage.
    let outcome = last_cron_outcome(&fixture).join(" ");
    assert!(
        outcome.starts_with("fail update repos:broken (fatal: "),
        "{outcome}"
    );
    assert_eq!(converged_stages(&fixture), None);
    let items = last_failure_items(&fixture);
    assert_eq!(
        items.first().map(|item| (item.0.as_str(), item.1.as_str())),
        Some(("repos", "broken")),
        "{items:?}"
    );
}

#[test]
fn cron_provider_reexec_carries_a_degraded_continuation_outward() {
    // The continuation under the new revision records its own outcome; the
    // outer run must report the same classification, not a plain `fail`.
    let fixture = Fixture::new("shdeps-cron-degraded-reexec");
    let output = pruning(&fixture, Some("cron"))
        .arg("--cron")
        .env("DOT_TEST_PROVIDER_ADVANCE_SOURCE", "1")
        .env(
            "DOT_TEST_PROVIDER_ADVANCED",
            fixture.home.join("provider-advanced"),
        )
        .env("DOT_TEST_PROVIDER_PRUNE_EXIT", "1")
        .output()
        .expect("cron reexec update with failing prune");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(fixture.home.join("provider-advanced").exists());
    let log = std::fs::read_to_string(dot::update_status::update_log_path(&fixture.state))
        .expect("cron outcome log");
    let outcomes: Vec<Vec<&str>> = log
        .lines()
        .map(|line| line.splitn(4, ' ').skip(1).collect())
        .collect();
    assert_eq!(
        outcomes,
        [
            ["degraded", "update", "prune:shdeps prune"],
            ["degraded", "update", "prune:shdeps prune"]
        ],
        "{log}"
    );
    assert_eq!(converged_stages(&fixture), Some("prune".to_string()));
    // The outer run hands the continuation's cause outward too, instead of
    // overwriting it with an empty record of its own.
    let items = last_failure_items(&fixture);
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].0, "prune");
}

#[test]
fn prune_is_skipped_when_repository_sync_fails() {
    let fixture = Fixture::new("shdeps-prune-sync-failure");
    let descriptors = fixture.home.join(".config/dot/overlays.d");
    std::fs::create_dir_all(&descriptors).expect("overlay descriptors");
    std::fs::write(
        descriptors.join("broken.conf"),
        format!(
            "url=file://{}\n",
            fixture.home.join("missing.git").display()
        ),
    )
    .expect("broken overlay descriptor");
    let output = pruning(&fixture, Some("always"))
        .output()
        .expect("update with sync failure");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = normalize_elapsed(&output.stdout);
    let text = String::from_utf8_lossy(&stdout);
    assert!(
        text.contains("[3/5] Prune      warning  repository sync failed; prune skipped"),
        "{text}"
    );
    assert_eq!(prune_record(&fixture), None);
}

#[test]
fn prune_is_skipped_for_a_frozen_generation() {
    // An invalid profile set freezes the installed links: the generation is
    // partial, so neither Tools nor Prune may trust the dependency config.
    let fixture = Fixture::new("shdeps-prune-frozen");
    std::fs::create_dir_all(fixture.home.join(".config/dot/profiles.d")).expect("profiles.d");
    let output = pruning(&fixture, Some("always"))
        .output()
        .expect("update with frozen links");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = normalize_elapsed(&output.stdout);
    let text = String::from_utf8_lossy(&stdout);
    assert!(
        text.contains("preserving installed overlay links"),
        "{text}"
    );
    assert!(
        text.contains("[3/5] Prune      warning  repository sync failed; prune skipped"),
        "{text}"
    );
    assert_eq!(prune_record(&fixture), None);
}

#[test]
fn prune_is_skipped_when_a_newer_key_changed_the_overlay_set() {
    // A newer key holds the overlay set: links and config hooks stay as
    // they are, and Prune must not remove packages the held overlays still
    // declare. Tools still runs (so Dot can upgrade) and the run stays
    // clean.
    let fixture = Fixture::new("shdeps-prune-newer-key");
    let descriptors = fixture.home.join(".config/dot/overlays.d");
    std::fs::create_dir_all(&descriptors).expect("overlay descriptors");
    let descriptor = descriptors.join("10-local.local.conf");
    std::fs::write(
        &descriptor,
        format!(
            "sync=none\npath={}\nfuture_key=1\n",
            fixture.home.join("local").display()
        ),
    )
    .expect("descriptor with a newer key");
    let output = pruning(&fixture, Some("always"))
        .output()
        .expect("update with a newer descriptor key");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = normalize_elapsed(&output.stdout);
    let text = String::from_utf8_lossy(&stdout);
    for row in [
        "[1/5] Overlays   warning  overlay set held for a newer dot",
        "[2/5] Tools      changed",
        "[3/5] Prune      warning  keys from a newer dot; prune skipped",
        "[4/5] Configs    warning  overlay set held; config hooks",
    ] {
        assert!(text.contains(row), "missing {row:?}: {text}");
    }
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "dot: overlay: warning: {}: unknown key 'future_key'; overlay 'local' skipped (newer dot?)\n{}\n",
            descriptor.display(),
            dot::update_engine::HOLD_WARNING
        )
    );
    assert_eq!(prune_record(&fixture), None);
}

#[test]
fn prune_is_skipped_while_an_installed_overlay_cannot_be_read() {
    // What only that overlay declares looks like an orphan. Tools still runs,
    // and Prune is back with the overlay.
    let fixture = Fixture::new("shdeps-prune-unreadable-overlay");
    fixture.with_overlay_files(&["tool.txt"]);
    let output = pruning(&fixture, Some("always")).output().expect("update");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let record = fixture.home.join("prune-record");
    std::fs::remove_file(&record).expect("prune ran");
    let home = fixture.home.join(".dotfiles-dev/home");
    let away = fixture.home.join("away");
    std::fs::rename(&home, &away).expect("lose the folder");

    let output = pruning(&fixture, Some("always")).output().expect("update");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = normalize_elapsed(&output.stdout);
    let text = String::from_utf8_lossy(&stdout);
    for row in [
        "[1/5] Overlays   warning  1 overlay kept unread",
        "[2/5] Tools      changed",
        "[3/5] Prune      warning  an overlay cannot be read; prune skipped",
        "[4/5] Configs    warning  overlay unreadable; config hooks skipped",
        "Done with errors",
    ] {
        assert!(text.contains(row), "missing {row:?}: {text}");
    }
    assert_eq!(prune_record(&fixture), None);
    assert!(std::fs::read_link(fixture.home.join("tool.txt")).is_ok());

    // As a `base` overlay it holds all of them, for the same reason.
    let profiles = fixture.home.join(".config/dot/profiles.d");
    std::fs::create_dir_all(&profiles).expect("profiles");
    std::fs::write(profiles.join("base.conf"), "version=1\noverlays=dev\n").expect("base profile");
    let held = pruning(&fixture, Some("always")).output().expect("update");
    assert_eq!(held.status.code(), Some(1), "{held:?}");
    let text = String::from_utf8_lossy(&held.stdout).into_owned();
    for row in [
        "base overlay unreadable; all links kept",
        "an overlay cannot be read; prune skipped",
    ] {
        assert!(text.contains(row), "missing {row:?}: {text}");
    }
    std::fs::remove_dir_all(&profiles).expect("no profiles again");

    // A later process of the same update does not say it again.
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("warning: dev overlay "), "{stderr}");
    let output = pruning(&fixture, Some("always"))
        .env(
            dot::update_engine::WARNED_ENV,
            stderr.trim_end_matches('\n'),
        )
        .output()
        .expect("continuation");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");

    std::fs::rename(&away, &home).expect("folder back");
    let output = pruning(&fixture, Some("always")).output().expect("update");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(prune_record(&fixture).is_some());
}

#[test]
fn prune_still_runs_when_only_a_selector_that_could_not_win_is_skipped() {
    // That selector changed nothing on this host, so the overlay set is
    // exactly what the newer Dot would link.
    let fixture = Fixture::new("shdeps-prune-skipped-selector");
    let config = fixture.home.join(".config/dot");
    let source = fixture.home.join("local-src");
    std::fs::create_dir_all(source.join("home")).expect("overlay source");
    let host = dot::platform::detect_host().expect("fixture host");
    for (file, body) in [
        (
            "profiles.d/base.conf",
            "version=1\noverlays=local\n".to_string(),
        ),
        (
            "overlays.d/10-local.local.conf",
            format!("sync=none\npath={}\n", source.display()),
        ),
        (
            "profile-selectors.d/10-host.conf",
            format!("version=1\nhost={host}\nprofile=base\n"),
        ),
        (
            "profile-selectors.d/20-newer.conf",
            "version=1\nprofile=base\nfuture_key=1\n".to_string(),
        ),
    ] {
        let path = config.join(file);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("config dir");
        std::fs::write(path, body).expect("profile fixture");
    }
    let output = pruning(&fixture, Some("always"))
        .output()
        .expect("update with a skipped selector");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("selector skipped (newer dot?)"),
        "{output:?}"
    );
    assert_eq!(
        prune_record(&fixture),
        Some(expected_prune_record(&fixture, false))
    );
}

#[test]
fn prune_is_skipped_when_shdeps_is_unavailable() {
    let fixture = Fixture::new("shdeps-prune-unavailable");
    let output = pruning(&fixture, Some("always"))
        .env("DOT_TEST_PROVIDER_BOOTSTRAP_FAIL", "1")
        .output()
        .expect("update without shdeps");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = normalize_elapsed(&output.stdout);
    let text = String::from_utf8_lossy(&stdout);
    assert!(
        text.contains("[3/5] Prune      warning  shdeps unavailable; prune skipped"),
        "{text}"
    );
    assert_eq!(prune_record(&fixture), None);
}

#[test]
fn prune_does_not_run_when_the_update_lock_is_busy() {
    let fixture = Fixture::new("shdeps-prune-lock-busy");
    let log = dot::log::Log::new(false, false);
    let mut sink = Vec::new();
    let guard = dot::update_lock::acquire(&fixture.state, false, &log, None, &mut sink)
        .expect("hold update lock");
    let output = pruning(&fixture, Some("cron"))
        .arg("--cron")
        .output()
        .expect("cron update while locked");
    assert_cli(&output, 75, b"", b"");
    assert_eq!(prune_record(&fixture), None);
    drop(guard);
}

#[test]
fn chatty_prune_output_is_truncated_without_stopping_the_provider() {
    // A 2 MiB removal report exceeds the capture limit; the provider must
    // still finish its removals instead of being stopped mid-prune.
    let fixture = Fixture::new("shdeps-prune-flood");
    let output = pruning(&fixture, Some("always"))
        .arg("--cron")
        .env("DOT_TEST_PROVIDER_PRUNE_FLOOD", "1")
        .output()
        .expect("cron update with chatty prune");
    assert_cli(
        &output,
        0,
        b"",
        b"  warning: shdeps prune output exceeded 1048576 bytes; the rest was discarded\n",
    );
    assert!(
        fixture.home.join("prune-record.finished").exists(),
        "prune provider was stopped before finishing"
    );
}

#[test]
fn provider_reexec_prunes_once_in_the_continuation() {
    // A Tools run that updates Dot itself hands off to the new revision
    // before Prune; only that continuation prunes.
    let fixture = Fixture::new("shdeps-prune-reexec");
    let output = pruning(&fixture, Some("always"))
        .env("DOT_TEST_PROVIDER_ADVANCE_SOURCE", "1")
        .env(
            "DOT_TEST_PROVIDER_ADVANCED",
            fixture.home.join("provider-advanced"),
        )
        .output()
        .expect("reexec update");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(fixture.home.join("provider-advanced").exists());
    let stdout = normalize_elapsed(&output.stdout);
    let text = String::from_utf8_lossy(&stdout);
    assert_eq!(text.matches("Prune      ok").count(), 1, "{text}");
    assert_eq!(
        prune_record(&fixture),
        Some(expected_prune_record(&fixture, false))
    );
}

#[test]
fn prune_env_does_not_leak_into_provider_children() {
    // Dot reads `DOT_SHDEPS_PRUNE` once; neither the provider update nor the
    // prune it runs (nor their hooks) sees the policy variable.
    let fixture = Fixture::new("shdeps-prune-env-scrub");
    let output = pruning(&fixture, Some("always"))
        .output()
        .expect("update with prune");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("prune-record.update-env"))
            .expect("provider update env record"),
        "unset\n"
    );
    assert_eq!(
        prune_record(&fixture),
        Some(expected_prune_record(&fixture, false))
    );
}

#[test]
fn handed_over_warnings_do_not_leak_into_provider_children() {
    // `DOT_UPDATE_WARNED` concerns the engine of one invocation only.
    let fixture = Fixture::new("shdeps-warned-env-scrub");
    let output = pruning(&fixture, Some("always"))
        .env("DOT_UPDATE_WARNED", "dot: overlay: warning: anything")
        .output()
        .expect("update with handed-over warnings");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("prune-record.update-warned"))
            .expect("provider update env record"),
        "unset\n"
    );
}

#[test]
fn unknown_prune_env_value_warns_and_never_blocks_the_update() {
    // A value only a newer Dot understands must not stop this one from
    // converging (and upgrading itself); it reads as `never`.
    let fixture = Fixture::new("shdeps-prune-env-unknown");
    let output = pruning(&fixture, Some("weekly"))
        .output()
        .expect("update with unknown prune mode");
    assert_cli(
        &output,
        0,
        CHANGED,
        b"  warning: ignoring DOT_SHDEPS_PRUNE=weekly; expected never, cron, or always\n",
    );
    assert_eq!(prune_record(&fixture), None);
}

/// `/proc/<pid>/stat` fails with ESRCH, not ENOENT, when its process is reaped
/// between the open and the read. Race the read against the reap of many
/// short-lived children; one ESRCH used to panic the probe.
#[cfg(target_os = "linux")]
#[test]
fn process_running_pid_treats_a_reap_during_the_read_as_stopped() {
    for _ in 0..300 {
        let mut child = Command::new("/bin/true")
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn short-lived child");
        let pid = i32::try_from(child.id()).expect("child pid fits pid_t");
        let poller = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while Path::new(&format!("/proc/{pid}")).exists()
                && std::time::Instant::now() < deadline
            {
                process_running_pid(pid);
            }
        });
        child.wait().expect("reap short-lived child");
        poller
            .join()
            .expect("probing a process as it is reaped must not panic");
    }
}

/// A converged client whose `dev` overlay links `.local/bin/hm`: the
/// fixture, the recorded link target, and the home link path.
fn overlay_heal_fixture(tag: &str) -> (Fixture, String, PathBuf) {
    let fixture = Fixture::new(tag);
    let target = fixture.with_overlay_files(&[".local/bin/hm"]);
    converge_overlay_heal_fixture(fixture, target)
}

/// Converge `fixture`, whose `dev` overlay ships `.local/bin/hm` with
/// home link `target`, and return [`overlay_heal_fixture`]'s triple.
fn converge_overlay_heal_fixture(fixture: Fixture, target: String) -> (Fixture, String, PathBuf) {
    let link = fixture.home.join(".local/bin/hm");
    let output = bounded_output(fixture.command(), 30);
    assert_eq!(
        output.status.code(),
        Some(0),
        "converging update failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_link(&link).expect("overlay link"),
        Path::new(&target)
    );
    (fixture, target, link)
}

const OVERLAY_CURRENT: &[u8] =
    b"[1/4] Overlays   running  checking overlay links                         Ns\n\
[1/4] Overlays   ok       1 overlay current                              Ns\n\
[2/4] Tools      running  checking configured dependencies               Ns\n\
[2/4] Tools      changed  1 changed                                      Ns\n\
\x20\x20changed  Cargo: 1 changed\n\
\x20\x20changed  ripgrep                      installed\n\
[3/4] Configs    running  checking config hooks                          Ns\n\
[3/4] Configs    ok       no config hooks                                Ns\n\
[4/4] Cleanup    running  normalizing worktree                           Ns\n\
[4/4] Cleanup    ok       no base repo                                   Ns\n\
Done in Ns. Reload your shell: source ~/.bashrc\n";

const OVERLAY_RESTORED: &[u8] =
    b"[1/4] Overlays   running  checking overlay links                         Ns\n\
[1/4] Overlays   ok       1 overlay current                              Ns\n\
[2/4] Tools      running  checking configured dependencies               Ns\n\
[2/4] Tools      changed  1 changed                                      Ns\n\
\x20\x20changed  Cargo: 1 changed\n\
\x20\x20changed  ripgrep                      installed\n\
\x20\x20changed  restored overlay link replaced during Tools: .local/bin/hm\n\
[3/4] Configs    running  checking config hooks                          Ns\n\
[3/4] Configs    ok       no config hooks                                Ns\n\
[4/4] Cleanup    running  normalizing worktree                           Ns\n\
[4/4] Cleanup    ok       no base repo                                   Ns\n\
Done in Ns. Reload your shell: source ~/.bashrc\n";

/// Intact links never rerun the link phase: the manifest the Tools stage
/// saw is still the published one when the update ends (any link phase
/// republishes it under a new inode), and nothing new renders.
#[test]
fn intact_overlay_links_leave_the_update_unchanged() {
    use std::os::unix::fs::MetadataExt as _;
    let (fixture, target, link) = overlay_heal_fixture("shdeps-overlay-heal-noop");
    let manifest = fixture.state.join("dot/overlay-links");
    let record = fixture.home.join("manifest-inode");
    let mut command = fixture.command();
    command
        .env("DOT_TEST_PROVIDER_INODE_OF", &manifest)
        .env("DOT_TEST_PROVIDER_INODE_RECORD", &record);
    let output = bounded_output(command, 30);
    assert_cli(&output, 0, OVERLAY_CURRENT, b"");
    let seen = std::fs::read_to_string(&record).expect("manifest inode the provider saw");
    let seen: u64 = seen
        .split_whitespace()
        .next()
        .and_then(|inode| inode.parse().ok())
        .expect("inode field");
    assert_eq!(
        std::fs::metadata(&manifest).expect("manifest").ino(),
        seen,
        "the link phase ran again after an update that replaced nothing"
    );
    assert_eq!(
        std::fs::read_link(&link).expect("overlay link"),
        Path::new(&target)
    );
}

/// Point the fixture provider's update at `link`, replacing it the way
/// `with` describes (see `DOT_TEST_PROVIDER_REPLACE_WITH`).
fn replacing(fixture: &Fixture, link: &Path, with: &str) -> Command {
    let mut command = fixture.command();
    command
        .env("DOT_TEST_PROVIDER_REPLACE", link)
        .env("DOT_TEST_PROVIDER_REPLACE_WITH", with);
    command
}

#[test]
fn overlay_link_replaced_by_tools_is_restored_in_the_same_update() {
    let (fixture, target, link) = overlay_heal_fixture("shdeps-overlay-heal");
    let raw = fixture.home.join(".local/share/shdeps/hm");
    let output = bounded_output(
        replacing(&fixture, &link, &format!("link:{}", raw.display())),
        30,
    );
    assert_cli(&output, 0, OVERLAY_RESTORED, b"");
    assert_eq!(
        std::fs::read_link(&link).expect("restored overlay link"),
        Path::new(&target)
    );
}

#[test]
fn overlay_link_repair_keeps_the_links_of_an_overlay_that_is_away() {
    let (fixture, target, link) = overlay_heal_fixture("shdeps-overlay-heal-away");
    let seed = fixture._scratch.path().join("away-seed");
    std::fs::create_dir_all(seed.join("home")).expect("away home");
    std::fs::write(seed.join("home/away.txt"), "away").expect("away file");
    git(&seed, &["init", "-q", "-b", "main"]);
    git(&seed, &["add", "-A"]);
    git(
        &seed,
        &[
            "-c",
            "user.name=f",
            "-c",
            "user.email=f@example.invalid",
            "commit",
            "-qm",
            "seed",
        ],
    );
    std::fs::write(
        fixture.home.join(".config/dot/overlays.d/20-away.conf"),
        format!("url=file://{}\noptional=true\n", seed.display()),
    )
    .expect("descriptor");
    let output = bounded_output(fixture.command(), 30);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let away = fixture.home.join("away.txt");
    assert!(std::fs::read_link(&away).is_ok(), "installed");
    std::fs::rename(&seed, fixture._scratch.path().join("hidden")).expect("hide remote");
    std::fs::remove_dir_all(fixture.home.join(".dotfiles-away")).expect("lose checkout");

    let output = bounded_output(replacing(&fixture, &link, "absent"), 30);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        std::fs::read_link(&link).expect("restored overlay link"),
        Path::new(&target)
    );
    assert!(std::fs::read_link(&away).is_ok(), "kept by the repair too");
}

#[test]
fn overlay_link_removed_by_tools_is_restored_in_the_same_update() {
    let (fixture, target, link) = overlay_heal_fixture("shdeps-overlay-heal-removed");
    let output = bounded_output(replacing(&fixture, &link, "absent"), 30);
    assert_cli(&output, 0, OVERLAY_RESTORED, b"");
    assert_eq!(
        std::fs::read_link(&link).expect("restored overlay link"),
        Path::new(&target)
    );
}

#[test]
fn overlay_link_restored_under_quiet_prints_nothing() {
    let (fixture, target, link) = overlay_heal_fixture("shdeps-overlay-heal-quiet");
    let raw = fixture.home.join(".local/share/shdeps/hm");
    let mut command = replacing(&fixture, &link, &format!("link:{}", raw.display()));
    command.arg("--quiet");
    let output = bounded_output(command, 30);
    assert_cli(&output, 0, b"", b"");
    assert_eq!(
        std::fs::read_link(&link).expect("restored overlay link"),
        Path::new(&target)
    );
}

/// Content a tool left where an overlay link was is refused with exactly
/// the warnings the next Overlays stage would print, and kept.
#[test]
fn overlay_path_replaced_with_content_is_refused_like_the_overlays_stage() {
    const REFUSED: &[u8] = b"  skip (would clobber untracked file): .local/bin/hm\n  \
skip (stale overlay path has local content): .local/bin/hm\n";
    let (fixture, _, link) = overlay_heal_fixture("shdeps-overlay-heal-refused");
    let output = bounded_output(replacing(&fixture, &link, "file"), 30);
    assert_cli(&output, 0, OVERLAY_CURRENT, REFUSED);
    assert_eq!(
        std::fs::read(&link).expect("provider content"),
        b"provider copy\n"
    );
    // The next update's Overlays stage refuses the same path with the same
    // warnings: the repair pass applied its rules, not looser ones.
    let output = bounded_output(fixture.command(), 30);
    assert_cli(&output, 0, OVERLAY_CURRENT, REFUSED);
    assert_eq!(
        std::fs::read(&link).expect("provider content"),
        b"provider copy\n"
    );
}

#[test]
fn overlay_link_restored_under_verbose_renders_only_its_note_after_tools() {
    let (fixture, target, link) = overlay_heal_fixture("shdeps-overlay-heal-verbose");
    let raw = fixture.home.join(".local/share/shdeps/hm");
    let mut command = replacing(&fixture, &link, &format!("link:{}", raw.display()));
    command.arg("--verbose");
    let output = bounded_output(command, 30);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let after_tools = stdout
        .split_once("Tools      changed")
        .map(|(_, rest)| rest)
        .expect("Tools row");
    let rows: Vec<&str> = after_tools
        .lines()
        .filter(|line| line.contains("overlay") || line.contains(".local/bin/hm"))
        .collect();
    assert_eq!(
        rows,
        vec!["  changed  restored overlay link replaced during Tools: .local/bin/hm"],
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_link(&link).expect("restored overlay link"),
        Path::new(&target)
    );
}

#[test]
fn failed_overlay_link_repair_fails_the_update_and_skips_config_hooks() {
    const FAILED: &[u8] =
        b"[1/5] Overlays   running  checking overlay links                         Ns\n\
[1/5] Overlays   ok       1 overlay current                              Ns\n\
[2/5] Tools      running  checking configured dependencies               Ns\n\
[2/5] Tools      changed  1 changed                                      Ns\n\
\x20\x20changed  Cargo: 1 changed\n\
\x20\x20changed  ripgrep                      installed\n\
\x20\x20failed   overlay links replaced during Tools could not be restored\n\
[3/5] Prune      running  skipping dependency prune                      Ns\n\
[3/5] Prune      warning  link repair failed; prune skipped              Ns\n\
[4/5] Configs    running  skipping config hooks                          Ns\n\
[4/5] Configs    warning  link repair failed; config hooks skipped       Ns\n\
[5/5] Cleanup    running  normalizing worktree                           Ns\n\
[5/5] Cleanup    ok       no base repo                                   Ns\n\
Done with errors in Ns. Reload your shell: source ~/.bashrc\n";
    let (fixture, _, link) = overlay_heal_fixture("shdeps-overlay-heal-failed");
    let pending = fixture.state.join("dot/overlay-links.pending");
    let raw = fixture.home.join(".local/share/shdeps/hm");
    let mut command = replacing(&fixture, &link, &format!("link:{}", raw.display()));
    command
        .env("DOT_TEST_PROVIDER_PLANT", &pending)
        .env("DOT_SHDEPS_PRUNE", "always");
    let output = bounded_output(command, 30);
    assert_cli(
        &output,
        1,
        FAILED,
        format!(
            "  warning: unsafe overlay recovery manifest; refusing to link: {}\n",
            pending.display()
        )
        .as_bytes(),
    );
    let last_run = std::fs::read_to_string(fixture.state.join("dot/update.last-run"))
        .expect("last-run record");
    assert!(last_run.ends_with(" fail manual\n"), "{last_run:?}");
    assert!(
        !fixture.home.join("prune-record").exists(),
        "prune ran after a failed link repair"
    );
    assert_eq!(std::fs::read_link(&link).expect("replaced link"), raw);
}

/// A conflict the Overlays stage already reported this run is not
/// reported again by the repair pass for a different path.
#[test]
fn overlay_link_repair_does_not_repeat_an_earlier_conflict() {
    let fixture = Fixture::new("shdeps-overlay-heal-conflict");
    let target = fixture.with_overlay_files(&[".local/bin/hm", ".config/conflict.conf"]);
    std::fs::create_dir_all(fixture.home.join(".config")).expect("config directory");
    std::fs::write(fixture.home.join(".config/conflict.conf"), b"mine\n").expect("user file");
    let (fixture, target, link) = converge_overlay_heal_fixture(fixture, target);
    const CONFLICT: &[u8] = b"  skip (would clobber untracked file): .config/conflict.conf\n  \
skip (stale overlay path has local content): .config/conflict.conf\n";
    let output = bounded_output(fixture.command(), 30);
    assert_cli(&output, 0, OVERLAY_CURRENT, CONFLICT);
    let raw = fixture.home.join(".local/share/shdeps/hm");
    let output = bounded_output(
        replacing(&fixture, &link, &format!("link:{}", raw.display())),
        30,
    );
    assert_cli(&output, 0, OVERLAY_RESTORED, CONFLICT);
    assert_eq!(
        std::fs::read_link(&link).expect("restored overlay link"),
        Path::new(&target)
    );
}
