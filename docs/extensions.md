# Extensions

Extensions are disabled unless configuration declares both
`extension_api=1` and a normalized absolute `extensions_dir`.

Version 1 discovers only these collections beneath that directory:

- `pre-sync.d/`
- `merge-hooks.d/`
- `doctor.d/`
- `tests/`

Other directories—including client-owned `git-hooks/`, `sley-hooks/`, and
helper libraries—are ignored by the standalone engine.

Hook names use an optional numeric ordering prefix plus a lowercase identity.
`NAME.serial.sh` adds a barrier without changing the identity or lexical sort
key. Duplicate identities are fatal before any extension runs. Each shell hook
runs in a fresh invocation of one validated Bash 4+ interpreter. A non-empty
`DOT_BASH` is a strict override. Otherwise Dot tries the inherited `BASH`, only
absolute `PATH` entries, `$PREFIX/bin/bash`, and fixed platform locations in
that order. Relative and empty `PATH` entries cannot substitute an interpreter
from the working directory. Selection is lazy and shared by every worker in an
invocation; obsolete `bash-v1` bootstrap hints are not consulted. `dot doctor`
uses the same cached probe when checking configured shell-hook or Shdeps
capabilities. Workers use `--noprofile` and `--norc`, start in `$HOME`, close
stdin, set `umask 077`, enable
`errexit`/`nounset`/`pipefail`, clear every resettable trap (merge, pre-sync,
and doctor workers then arm their own failure-note traps, described below),
and start with `extglob`, `nocasematch`, and `nullglob` disabled. POSIX shell
semantics do not let a shell reset signals it inherited as ignored, so those
exact host dispositions (notably GitHub runners' ignored `SIGPIPE`) can remain
visible. Each worker receives a different private `TMPDIR`.

Ordinary exported client variables remain available because configuration
policy can legitimately depend on platform and tool context. Bash startup and
parser controls do not: exported functions, `BASH_ENV`, `ENV`, `CDPATH`,
`GLOBIGNORE`, `BASH_COMPAT`, `POSIXLY_CORRECT`, `BASH_XTRACEFD`, `BASHOPTS`,
and `SHELLOPTS` are removed before the fresh interpreter starts. XDG variables
are replaced with the absolute roots already resolved by `dot`. A worker can
change its own functions, variables, options, or traps, but that state cannot
reach the coordinator or another extension. Merge hooks define `merge()`;
pre-sync extensions define `prepare()`; doctor extensions define `doctor()`.
All entry points receive no arguments.

Merge, pre-sync, and doctor workers run their extension with `errtrace`
(`set -E`) and `ERR`, `RETURN`, and `EXIT` traps that note where a failure
stopped it: the file, line, and command of a failing command under `set -e`,
or of an explicit nonzero `return` in the entry point (so a silent guard such
as `[[ -f $file ]] || return 1` in `prepare()` names its line). A failing
`return` in a nested function, or a failure inside a public helper, is
reported at the line in the entry point that called it. An entry point
written on one line, or one that ends on a failing command after a nested
failure, has no return line to name, so its note gives only the last command.
A failed merge hook shows the note after its output, a failed pre-sync
extension as a line under its warning, and a failed doctor extension in its
row. A merge hook that printed nothing, or only its title, also records the
note as its failure detail. Of a failed merge hook that printed more than 20
lines, an update on a terminal shows the last 20 and the path of a file with
the whole output: `$XDG_STATE_HOME/dot/hook-output/<hook>.log`. The file is
readable only by its owner, holds no credentials of URLs, and is removed when
the hooks run again. Without a terminal, the update prints everything.

Each worker runs in its own session, and Dot stops everything left in it
once the entry point returns. A process that outlives the hook outside its
process group, such as a fire-and-forget telemetry or logging helper that a
tool the hook ran left behind, cannot be stopped safely on platforms without
pidfds (macOS). There it can end by itself while Dot verifies the teardown,
which takes two to three seconds as long as anything is left. If it, or
something it started, is still running after that, Dot leaves it alone and fails
the hook even when the entry point returned 0. For merge hooks and pre-sync extensions, a hook that
otherwise succeeded then reads `cleanup incomplete` instead of `failed`
(`warning: merge cleanup incomplete`, `warning: pre-sync extension cleanup
incomplete: <name>`), followed by a detail line such as `cleanup incomplete:
the hook exited 0, but pid 4242 (helper, parent 1) was left running in the
hook's session`, which is also the run's recorded failure detail. A hook that
also failed on its own still reads `failed` and keeps its failure note, with
the teardown detail after it. On any platform, the same wording also appears
when teardown cannot prove that every process stopped (`dot could not
confirm that the hook's processes stopped`, or `a program that the hook put in
the background was left running`), and that run exits 125; on
Linux and Android, where an escaped process can be stopped, that is the only
case. Doctor extensions and deactivation hooks
still report a plain failure. The fix is to make the lingering tool exit
with the hook (most such helpers have an opt-out) rather than to change the
hook.

Only the entry point carries the trace attribute (`declare -ft`), not every
function (`set -T`), so a `trap ... RETURN` that a hook sets inside a helper
fires only on returns from that helper and the entry point, never on returns
from functions the helper calls. Two consequences of tracing the entry point:
a `RETURN` or `DEBUG` trap the hook sets at file level also fires inside, or
on return from, the entry point; and a `RETURN` trap the hook leaves armed
replaces the worker's, as does replacing `ERR` or `EXIT`, which leaves later
failures unlocated. Deactivation hooks run without these traps.

A Git-backed overlay may also provide the repository-only entry point
`dot/profile-deactivate`, defining `deactivate()`. Dot records only validated
Git overlays that provide this file. When a later profile deselects one, the
saved checkout identity is revalidated and the hook runs after the smaller
link generation is installed but before active merge hooks run.
`DOT_RETIRING_OVERLAY` names the overlay and the ordinary `OVERLAYS` family is
empty, so cleanup cannot accidentally treat retired fragments as active. The
hook must be idempotent and remove only state it can prove it owns; packages,
caches, credentials, and other user state should normally remain. A failure is
reported by `dot update`, remains visible in `dot doctor`, and is retried on the
next update. Filesystem-backed `sync=none` overlays cannot register executable
deactivation hooks.

Pre-sync extensions run serially in lexical order after candidate and local-
overlay preflight but before any repository fetch, pull, clone, or checkout
mutation. The first failure aborts repository synchronization. They use the
same hook API and fresh-worker trust boundary as merge hooks, but exist only
for client-owned prerequisites that genuinely must precede network access (for
example an SSH host-alias block needed to clone an optional private overlay).
Generic dot does not interpret the prepared application or transport state.

One read-only exception precedes pre-sync: while the base repository is
fetched, `dot update` may query the remotes of overlays that are already
cloned (`git ls-remote`, without a terminal or credential prompts) and later
skip an overlay fetch that the query proves would change no ref. The queries
write nothing locally. Any change to the overlay's Git configuration or to
`~/.ssh/config` after a query, for example by a pre-sync extension, discards
it, so that overlay is fetched after pre-sync as before. A skipped fetch
reflects the remote as of the query: normally a few seconds before the round
that would otherwise have fetched, and never more than a minute.

The configured extension root and every directory component beneath it must be
real directories, user-owned, and not group/other writable. Implementations
must also be user-owned, not group/other writable, and have one hard link. A
leaf implementation symlink is accepted only when the active private overlay
manifest authorizes its exact literal target, the recorded owner is a currently
active Git overlay with the expected origin, and the resolved file remains
inside that owned checkout's `home/` tree. Stale manifest entries and symlinked
directory components are rejected. Support modules are loaded with
`dot_hook_source RELATIVE_PATH`, which applies the same validation immediately
before sourcing. Non-shell helpers use `dot_hook_file RELATIVE_PATH`; it
applies the same validation and sets `REPLY` to the trusted path without
executing it. Sourced modules share the worker's global scope and see no
positional arguments; use ordinary assignments or functions at top level, not
`local`, which is meaningful only inside a function body.

## API contract

The supported helper inventories are the normative signature/status/result
reference:

- [`hook-api-v1.tsv`](../lib/dot/public/hook-api-v1.tsv)
- [`doctor-api-v1.tsv`](../lib/dot/public/doctor-api-v1.tsv)
- [`test-api-v1.tsv`](../lib/dot/public/test-api-v1.tsv)

Arguments are positional and must match the inventory exactly; fixed-arity
helpers return 2 for misuse. Values printed by a helper go to stdout. Allocation
helpers instead set the worker-global `REPLY`, which callers must consume before
calling another helper. File helpers run under the top-level `dot update` lock,
but parallel hooks must not target the same destination; name a hook
`NAME.serial.sh` when it shares mutable state with another hook. A temporary
returned by `dot_sibling_tmp_for` belongs to the caller until
`dot_commit_tmp TEMP DESTINATION` consumes that prepared sibling or the caller
removes it after failure.

Retirement hooks that derive a new file from an existing destination must use
the generation helpers so a user edit cannot be overwritten between read and
publication. Capture with `generation=$(dot_file_generation "$destination")`,
then publish through
`dot_commit_tmp_if_generation "$temporary" "$destination" "$generation"` or
remove through `dot_remove_if_generation "$destination" "$generation"`.
These conditional mutations fail when the file, parent directory, or supported
file type changed. A prepared temporary may be consumed even when publication
fails, so callers should remove it with `rm -f` on the failure path. Recovery
uses a private same-directory journal and preserves any late winner. A journal
a crash left behind still recovers after a reboot that renumbers the
filesystem's device: the recorded parent and files are recognized by inode
and by a birth time no later than the journal. Where `stat` cannot report a
birth time (BusyBox, coreutils before 8.31, filesystems that store none) the
device must still match.

This merge hook exercises every hook API surface. Real hooks normally use only
the subset owned by their target format:

```bash
merge() {
  dot_hook_file merge-hooks.d/lib/renderer.py || return
  renderer=$REPLY
  dot_hook_source merge-hooks.d/lib/parser.sh || return
  family=$(dot_hook_family example) || return
  dot_hook_family_files example >/dev/null || return
  dot_hook_family_files_matching example '*.json' >/dev/null || return
  while IFS= read -r source; do
    relative=$(dot_hook_family_relpath example "$source") || return
    marker=$(dot_hook_family_marker_name example "$source") || return
    dot_hook_log "reading $relative"
  done < <(dot_family_files "$family")
  dot_family_files_matching "$family" '*.json' >/dev/null || return

  dot_hook_platform_match 'linux,macos' || return 0
  dot_hook_host_match '!retired-host' || return 0

  expanded=$(dot_expand_home '$HOME/.config/example/config') || return
  dot_xdg_path config example/config || return
  destination=$REPLY
  dot_hook_log "HOME-relative input expands to $expanded"

  dot_sibling_tmp_for "$destination" || return
  temporary=$REPLY
  printf '%s\n' generated >"$temporary" || return
  dot_commit_tmp "$temporary" "$destination" || return
  dot_write_text_if_changed "$destination" generated || return

  if dot_json_available; then
    dot_json_layer example layer.json settings.json '.d[0] * .s[0]' || return
  fi
  block=$(dot_managed_block_build '# dot:example' source.conf body) || return
  dot_managed_block_strip '# dot:example' "$block" >/dev/null || return
  dot_managed_block_strip_family '# dot:' "$block" >/dev/null || return
  dot_managed_block_merge "$HOME/.config/example/managed.conf" "$block" || return
  dot_managed_block_merge_family \
    "$HOME/.config/example/family.conf" '# dot:' "$block" || return
  dot_tool_present git || dot_hook_warn 'git is unavailable'
}
```

A normal `dot update` drops the output of a merge hook that succeeds, except
its warnings: each `dot_hook_warn` becomes one line, `warning: NAME: TEXT`, also
where the hook redirects its own stderr. `--quiet` and `--cron` runs leave these
lines out and keep them for `dot doctor` (see
[Cron update status](configuration.md#cron-update-status)), and `--verbose` shows
the whole output instead. So warn only about something the reader can act on, and
use `dot_hook_log` for a state that is normal on that machine; otherwise the line
comes back with every update. Word a warning the same way each time, without a
temporary path or a clock time, so that doctor can tell how long it has stood.

`dot_json_layer LABEL SOURCE DESTINATION FILTER` treats parser/merge rejection as
a handled warning and leaves or rebuilds the destination according to the
documented generated-config recovery policy; allocation or publication failure
returns nonzero. `dot_write_text_if_changed` preserves an unchanged destination
inode. Family helpers print one deterministic path per line, with filtering
applied before `.replace` winner selection.

A merge hook may declare the live files it maintains in a `.outputs` sidecar
next to its script: `10-example.sh` (or `10-example.serial.sh`) reads
`10-example.outputs`. The sidecar lists one path per line; blank lines and
`#` comments are ignored, and each entry supports the same leading `~`,
`$HOME`, and `${HOME}` expansion as `dot_expand_home`. Entries must expand
to absolute paths. `dot doctor` fails unless every declared output exists.
It does not compare modification times: `dot_write_text_if_changed` and the
managed-block helpers leave an unchanged output untouched, so a correct
output is routinely older than its hook. Hooks without a sidecar (or with an
empty one) are not verified and file no row. Each missing output gets its own
row, while healthy hooks are summarized in a single row. Sidecars pass the
same ownership and writability validation as hook scripts.

Doctor extensions report structured records only; ordinary stdout/stderr is
diagnosed as out-of-band output. Each result helper accepts `LABEL [DETAIL]`
except the one-argument section helper. An empty `DETAIL` renders exactly like
an omitted one. `dot_doctor_info` records a configuration fact that is neither
a passed nor a skipped check; it renders with `›` and is never counted.

Keep `DETAIL` to one short clause. Two attachment helpers carry the rest,
each taking one `TEXT` and attaching it to the closest
ok/warn/fail/skip/info row the extension filed before it:

- `dot_doctor_item TEXT` adds one list entry (a path, a package, a key). Items
  render as indented `- TEXT` lines; past five, the rest fold into one
  `+N more` line.
- `dot_doctor_hint TEXT` adds one next step, rendered as a `→ TEXT` line after
  the items.

Attachments are not rows and never count. An empty `TEXT` is dropped. One
filed before any row, or right after a section, has nothing to attach to and
is reported as an invalid result, even when its `TEXT` is empty.

```bash
doctor() {
  dot_doctor_source doctor.d/lib/checks.sh || return
  dot_doctor_section 'Example'
  dot_doctor_ok 'configuration exists' "$(dot_doctor_display_path "$HOME/.config/example")"
  dot_doctor_warn 'optional cache missing' 'it will be rebuilt'
  dot_doctor_fail 'required executable missing' 'install example-tool'
  dot_doctor_skip 'remote probe' 'offline mode'
  if declare -F dot_doctor_info >/dev/null; then
    dot_doctor_info 'selected backend' 'example'
  else
    dot_doctor_ok 'selected backend' 'example'
  fi
  local lock stale=("$HOME/.cache/example/a.lock" "$HOME/.cache/example/b.lock")
  if declare -F dot_doctor_item >/dev/null; then
    dot_doctor_warn "${#stale[@]} stale locks"
    for lock in "${stale[@]}"; do
      dot_doctor_item "$(dot_doctor_display_path "$lock")"
    done
    dot_doctor_hint 'run example-tool unlock'
  else
    dot_doctor_warn "${#stale[@]} stale locks" \
      "${stale[*]}; run example-tool unlock"
  fi
}
```

which renders as:

```text
  ⚠ 2 stale locks
    - ~/.cache/example/a.lock
    - ~/.cache/example/b.lock
    → run example-tool unlock
```

Base and overlay extensions update independently of the installed `dot`, so
an extension must work against both an older and a newer coordinator:

- Helpers are only ever added. Probe a helper newer than your oldest
  supported `dot` with `declare -F` before calling it, as above for
  `dot_doctor_info`, `dot_doctor_item`, and `dot_doctor_hint`; an older
  coordinator reports an unknown record kind as an invalid result. The
  helpers ship with the coordinator that renders their records, so the probe
  is reliable. Never write records except through the helpers.
- Each extension has a deadline: `DOT_DOCTOR_TIMEOUT` seconds (default 60;
  `0` disables it), measured from its launch. Past it the coordinator stops
  the extension's whole session, keeps the records it already filed, reports
  `<name> doctor extension timed out`, and continues with the rest. Older
  coordinators have no deadline, so an extension must bound its own probes
  and must not rely on being stopped.
- An extension that fails the trust checks never runs, and the other
  extensions still run. Refused links (dangling, or into a checkout that is
  not an active overlay's, as after a rename or an overlay error) share one
  `doctor extension(s) refused` row that names them and the next step; a
  refused regular file gets its own row. Older coordinators skipped every
  extension in either case.
- A file whose name is not a valid identity (`NN-name.sh` or `name.sh`, with
  lowercase letters, digits, and hyphens), or whose identity an earlier file
  in lexical order already claims (`20-tools.sh` and `21-tools.sh`), is
  refused the same way, with a row naming the file and the fix. The other
  extensions still run, including the first claimant of a duplicated
  identity. Older coordinators ran no extension at all in this case.
- An extension that exits nonzero gets a `<name> doctor extension failed` row
  with its exit status and, when a failing command under `set -e` or an
  explicit nonzero `return` stopped it, the file, line, and command (for a
  public helper that rejected its arguments, the line that called it and the
  helper's name). For a pipeline that fails under `pipefail` in an element
  other than its last, Bash exposes only the last element's command and
  line, so the row shows
  `pipeline with statuses 1 0, ending in: <last command>` with each
  element's exit status. A file that fails while it is being sourced says so. The last lines of its captured
  output are listed below the row. Older coordinators showed only the
  output, which is often empty. Setting your own `EXIT` trap leaves just the
  exit status.

The coordinator owns rendering, counters, ordering, and aggregate exit status;
extensions must not inspect or mutate those internals. `dot_doctor_display_path`
only formats a path for human output and has no filesystem side effects.

Doctor extensions run concurrently through a bounded window of
`DOT_DOCTOR_JOBS` workers (default: `DOT_UPDATE_JOBS`, else the CPU count).
Records still render in lexical discovery order, exactly as a serial run
produces them, and each extension keeps its own private `TMPDIR`. Extensions
are diagnostics: they must not depend on another extension's side effects or
race on shared mutable state; a cache they refresh must be published
atomically (for example, a sibling temporary plus `mv`). Extensions start
alongside the core checks and render after them; `DOT_DOCTOR_JOBS=1` restores
strictly serial execution. After cancellation no further extension
starts; running workers receive the forwarded signal and are reaped, and only
the extension whose records were next to render is still reported.

`dot_doctor_run_bounded SECONDS COMMAND [ARG ...]` runs one external probe
through Dot's native process supervisor. Feature-probe it with `declare -F`
because older coordinators do not provide the helper. Decimal nonnegative
seconds are accepted; textual zero (including `0.0`) disables the deadline.
Positive values below nanosecond resolution remain a one-nanosecond deadline.
The command inherits stdin, stdout, stderr, umask, and nonreserved extra
descriptors. The supervisor returns the child
status, `124` for a deadline, `125` for invalid input or unavailable/unproven
supervision, `126` for a nonexecutable target, `127` for a missing target, or
`128 + signal` for handled cancellation. Every return attempts
owned descendant cleanup with TERM/KILL escalation while retaining safe process
identity; an unproven cleanup returns `125`. Dot uses its standard nominal
one-second TERM grace plus bounded discovery and KILL verification. No Bash job
control is involved.

`DOT_RUN_BOUNDED` is the absolute path of the public executable
`lib/dot/public/run-bounded-v1`, exported to doctor and test workers. It takes
the same arguments and execs the native supervisor, so callers needing direct
PID cancellation can invoke it without an extra shell wrapper. It is also
available from a source checkout or release independently of a configured
client: `dot run-bounded-v1 SECONDS COMMAND [ARG ...]` bypasses normal Dot
configuration, source discovery and output relays. Internal supervision
channels are private. The shell helper preserves nonreserved extra descriptors,
including FDs 3 and 9; its interpreter can reserve descriptors such as Bash's
FD 255. Invoke the native `dot run-bounded-v1` entry directly when arbitrary
descriptor numbers must be preserved. This interface does not depend on Python
or an external timeout command.

`DOT_HOST_GIT` is the absolute path of the first Git on `PATH` outside `HOME`,
which Dot also uses for its own commands. Hook and doctor workers get it when the
machine has one. Hooks can use
`"${DOT_HOST_GIT:-git}"` for local questions, such as `hash-object`, without
starting a wrapper that the client keeps in its own `PATH`. Use plain `git` for
anything that reaches a remote or runs a hook.

Test extensions are executable `tests/*-test` programs. By default, `dot test`
runs those client suites in parallel. The provider-owned `dot` suite remains
available through `dot test dot`, or alongside client suites in an unfiltered
run when `DOT_TEST_INCLUDE_PROVIDER=1`; exact and prefix filters otherwise
select a subset. A release installation ships no provider corpus, so there the
selected provider suite skips with that reason; it runs from a checkout.
Started from a linked worktree of the base repository, it runs
that worktree's suites. A separate clone of the base repository and any
checkout of an overlay are not picked up: started from one whose suites do not
run, it says so before the first suite and after the result. An overlay
checkout's own test files run with
`DOT_TEST_TESTS_DIR=<checkout>/home/.local/lib/dotfiles/tests dot test`. That
only chooses the test files: from there, `DOT_TEST_SOURCE_HOME` stays the
installed home, so a suite that finds its code through it still tests the
installed code. A suite that should test its own checkout finds it from its own
path. Each suite receives isolated temp, cache, and state roots,
closed stdin, `DOT_TEST_HOST_HOME`,
`DOT_TEST_SOURCE_HOME`, and an absolute `DOT_TEST_REPORTER`. The runner
removes the caller's live-session pointers: `TMUX`, `TMUX_PANE`,
`HERDR_BIN_PATH`, `HERDR_CONFIG_PATH`, `HERDR_ENV`, `HERDR_PANE_ID`,
`HERDR_SESSION`, `HERDR_TAB_ID`, `HERDR_WORKSPACE_ID`,
`VSCODE_IPC_HOOK_CLI`, `VSCODE_GIT_IPC_HANDLE`, `WEZTERM_UNIX_SOCKET`,
`WEZTERM_PANE`, `DISPLAY`, `WAYLAND_DISPLAY`, and `SSH_AUTH_SOCK` are unset.
When `TERM_PROGRAM=herdr`, that identity and its `TERM_PROGRAM_VERSION` are
unset as well. `TMUX_TMPDIR=/dev/null`, `HERDR_SOCKET_PATH=/dev/null/herdr.sock`,
`HERDR_CLIENT_SOCKET_PATH=/dev/null/herdr-client.sock`, `BROWSER=false`, and
`DBUS_SESSION_BUS_ADDRESS=disabled:` block automatic connections to the user's
multiplexers, URL openers, and D-Bus session. A suite that needs a tmux server
passes `-S` with a socket under `DOT_TEST_SYSTEM_TMPDIR` or sets its own
`TMUX_TMPDIR`. A Herdr suite substitutes test sockets and uses a private
`XDG_CONFIG_HOME` for commands that explicitly target a named session.
Suites that exercise the other variables set their own fakes.
Routes these variables do not govern, such as macOS `open` and `pbcopy`,
desktop-mode `xdg-open`, and Python's `webbrowser` trying its other
browsers, remain the suite's to avoid.
`DOT_TEST_TIMEOUT` names the same portable, versioned timeout command used by
the coordinator for suites that need bounded subcommands; its first argument
must be a finite positive duration in seconds, optionally suffixed with `s`,
`m`, `h`, or `d`. Set `DOT_TEST_TIMEOUT_EXPIRED_FILE` to a private path when a
caller must distinguish an enforced deadline from a child that itself exits
124; the command clears stale marker state before launch, removes the variable
from the child's environment, and creates the marker only for an actual
timeout. It exits `126` for a nonexecutable target and `127` for a missing one.
When the launch fails for another reason, it exits `125` with that reason on
stderr, so it cannot pass for a command that refused with `126`; earlier
versions exited `126` without a message. The duration starts after the launch,
which has its own limit of 30 seconds. When standard input is a pipe or a
socket, its relay starts after the command and has 5 seconds; that failure also
exits `125`, and its message says that the command had started. A suite must
invoke the reporter exactly once with
`complete PASSED FAILED` or `skip [REASON]`. Exit zero without a valid record is
an incomplete failure, so display prose is never parsed as machine state. The
runner enforces a bounded timeout and terminates the suite process session on
timeout or cancellation.

A parallel run starts the suites that took longest last time first, so that a
long suite does not start late and hold up the end of the run. Suites it has
not timed yet start before those it has. Among those, the optional header
`# dot-suite-priority: early` starts a suite ahead of the others, which helps on
hosts with no recorded times, such as fresh CI runners. Result lines appear as
suites finish, but the order in which suite output is shown at the end does not
depend on recorded times. Passing suites' durations are kept in
`${XDG_STATE_HOME:-~/.local/state}/dot/test-durations`; deleting that file is
safe and only loses the ordering until the next run.
Extensions execute as standalone programs with their declared interpreter and
normal user authority; they are trust-validated and isolated from one another,
not sandboxed.

The inventories remain machine-readable so CI can reject accidental additions,
removals, or signature drift. Extensions execute with the full authority of the
user; these checks prevent accidental substitution, not a same-user sandbox
escape.
