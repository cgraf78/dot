#!/usr/bin/env bash

# shellcheck disable=SC1090,SC1091 # Runtime-root and trusted hook paths are dynamic.
# shellcheck disable=SC2034 # REPLY_* values are consumed by sourced public APIs.

# Rust validates and decodes the capability context before entering this
# interpreter boundary. This adapter exposes only the versioned shell API that
# user-authored hooks need, then invokes the selected public hook entry point.
set -euo pipefail

CDPATH=
umask 077
shopt -u extglob nocasematch nullglob
trap - EXIT HUP INT QUIT TERM PIPE ALRM USR1 USR2 ERR DEBUG RETURN

mode=$1
script=$2
result=$3
context=$4

exec 3<"$context"
rm -f -- "$context"
IFS= read -r -d '' stage <&3
IFS= read -r -d '' set_kind <&3
IFS= read -r -d '' retiring_name <&3
IFS= read -r -d '' retiring_root <&3
IFS= read -r -d '' record_count <&3
OVERLAYS=()
for ((record_index = 0; record_index < record_count; record_index++)); do
  IFS= read -r -d '' record <&3
  OVERLAYS+=("$record")
done
exec 3<&-

set --
REPLY_STAGE=$stage
REPLY_SET_KIND=$set_kind
cd "$HOME"

# shellcheck source=../xdg.sh
. "$DOT_SOURCE_ROOT/lib/dot/public/xdg.sh"
# shellcheck source=stat.sh
. "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/stat.sh"
# Snapshot the pre-existing functions so only the overlay allowlist below
# survives the library sources. Membership against the newline-joined
# snapshot needs one process listing and no per-item forks, and stays
# compatible with Bash 3.2, which ships no associative arrays. The name
# stays quoted inside the pattern so glob characters in it match
# literally; function names cannot contain newlines.
existing_functions=$(compgen -A function)
existing_functions=$'\n'"$existing_functions"$'\n'
# shellcheck source=repos/config.sh
. "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/repos/config.sh"
# shellcheck source=repos/overlays.sh
. "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/repos/overlays.sh"
while IFS= read -r function_name; do
  case $existing_functions in
    *$'\n'"$function_name"$'\n'*) continue ;;
  esac
  case $function_name in
    _overlay_link_target | _overlay_own_regular_file | \
      _overlay_private_mode | _overlay_private_regular_file | \
      _overlay_parse_manifest_record | _overlay_manifest_safe | \
      _overlay_manifest_text_valid | \
      _overlay_is_worktree | _overlay_effective_url | \
      _overlay_origin_matches | _overlay_checkout_matches) ;;
    *) unset -f "$function_name" ;;
  esac
done < <(compgen -A function)
unset existing_functions function_name
# shellcheck source=extension-trust.sh
. "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/extension-trust.sh"

if [[ $mode == deactivate ]]; then
  DOT_RETIRING_OVERLAY=$retiring_name
  DOT_RETIRING_OVERLAY_ROOT=$retiring_root
  readonly DOT_RETIRING_OVERLAY DOT_RETIRING_OVERLAY_ROOT
  export DOT_RETIRING_OVERLAY DOT_RETIRING_OVERLAY_ROOT
  OVERLAYS=()
fi
readonly -a OVERLAYS
if [[ $mode == pre-sync ]]; then
  DOT_PRE_SYNC_STAGE=$stage
  readonly DOT_PRE_SYNC_STAGE
  export DOT_PRE_SYNC_STAGE
fi

unset -f merge prepare deactivate doctor 2>/dev/null || true

# Failure notes for doctor, merge, and pre-sync extensions. Under `set -e` a
# failing command ends the extension with no output, which surfaces as a bare
# failure row. The ERR trap notes the last failure in this shell (errtrace
# carries it into functions); the EXIT trap hands the note to the coordinator
# only when the worker fails. An explicit `exit` other than the noted command
# means the note is about a failure the extension tolerated under `set +e`, so
# it is dropped; any other failing command overwrites the note itself, and
# inside a sourced file or `eval` the exit-time command is the enclosing one,
# so only `exit` can be compared. The note lives in shell variables because
# subshells and command substitutions, where a failing command does not stop
# the extension, must not leave one behind. It names the innermost frame
# outside Dot's own runtime: a helper that rejects its arguments fails inside
# the public API, but the fix belongs on the extension line that called it.
# Reaching this file's own top level means the extension file failed to load,
# or the entry point itself returned the status; only the phase and last
# command are known then. The note path is the coordinator's
# `doctor_orchestrator::failure_path`; deriving it from the readonly result
# path keeps an extension's own `result` variable out of it.
_dot_hook_failure_file=$result.failure
readonly _dot_hook_failure_file
# Where `_warn` also files a merge hook's warnings, so that an update can show
# them when the hook succeeds (`merges::warnings_path`). The other phases need
# no file: pre-sync keeps stderr apart, and nothing reads one for the rest.
_dot_hook_warnings_file=
[[ $mode != merge ]] || _dot_hook_warnings_file=$result.warnings
readonly _dot_hook_warnings_file
_dot_hook_phase=load
_dot_hook_failure=()
_dot_hook_return_note=()
_dot_hook_return_site=
_dot_hook_return_function=
_dot_hook_return_line=
_dot_hook_entry=
_dot_hook_noted=()

# Describe the failure at the caller's caller: frame 0 is this helper and
# frame 1 the trap handler that called it, so the walk starts at frame 2.
_dot_hook_note() {
  local status=$1 command=$2 frame where='' root=${DOT_EXTENSIONS_DIR:-}
  local -a pipe=("${@:3}")
  # `${pipe[*]}` joins with IFS; the extension's own IFS must not leak.
  local IFS=' '
  root=${root%/}
  # Under `pipefail` a pipeline whose last element succeeded failed in an
  # earlier one, yet Bash names only the last element (and its line):
  # the earlier element ran in a subshell whose own ERR trap is gone.
  # Mark the pipeline and list each element's status rather than blame
  # a command that succeeded; the statuses lead so the coordinator's
  # length cap cannot cut them. Statuses that are all zero belong to an
  # earlier pipeline (a redirection on a group can fail after it), and
  # `[[` and `((` leave the previous pipeline's statuses in place, so
  # neither counts. A public helper's name below still wins.
  if ((${#pipe[@]} > 1)) && [[ ${pipe[${#pipe[@]} - 1]} == 0 &&
    " ${pipe[*]} " == *[1-9]* && $command != '[['* &&
    $command != '(('* ]]; then
    command="pipeline with statuses ${pipe[*]}, ending in: $command"
  fi
  for ((frame = 2; frame < ${#BASH_SOURCE[@]}; frame++)); do
    case ${BASH_SOURCE[frame]} in
      "$0") break ;;
      "$DOT_SOURCE_ROOT"/lib/dot/*) command=${FUNCNAME[frame]} ;;
      *)
        where=${BASH_SOURCE[frame]}
        [[ -z $root ]] || where=${where#"$root"/}
        where+=:${BASH_LINENO[frame - 1]}
        break
        ;;
    esac
  done
  # The worker's own `. "$script"` line says nothing about the cause.
  [[ -n $where || $_dot_hook_phase != load ]] || command=
  _dot_hook_noted=("$status" "$_dot_hook_phase" "$where" "$command" "$2")
}

# ERR fires after a failing `return N` has already unwound to the caller, so
# its own frames point at the call site. The RETURN trap that ran just before
# it saw the `return` line itself. That trap cannot see the returned status
# (its `$?` is the status of the command before `return`), so it records the
# return's command text and its function's call site instead, and ERR adopts
# that note, with its own status, only when it is that same return arriving:
# the same command, failing at that call site. A note left behind by a
# handled failure elsewhere never matches.
#
# An entry point that falls off its end after a nested `return N` still shows
# that `return N` as its command, but on its own definition line, which names
# no return the hook wrote, so that note is not adopted and ERR reports the
# call instead. A one-line entry point's real `return` falls back the same
# way, since the two cannot be told apart there.
_dot_hook_note_failure() {
  if ((${#_dot_hook_return_note[@]} == 5)) &&
    [[ ${_dot_hook_return_note[4]} == "$2" &&
      $_dot_hook_return_site == "${BASH_SOURCE[1]-}:${BASH_LINENO[0]-}" ]] &&
    _dot_hook_return_located; then
    _dot_hook_failure=("$1" "${_dot_hook_return_note[@]:1}")
  else
    _dot_hook_note "$@"
    _dot_hook_failure=("${_dot_hook_noted[@]}")
  fi
  _dot_hook_return_note=()
}

# Whether the pending return note names a real `return` line: anything but
# the entry point's own definition line (see above). `declare -F` reports
# that line only under `extdebug`, and turning `extdebug` off also clears
# errtrace and functrace, so the hook's own settings are restored exactly.
# This runs only when ERR is about to adopt a note.
_dot_hook_return_located() {
  local had_extdebug=0 flags=$- name='' line=''
  [[ $_dot_hook_return_function == "$_dot_hook_entry" ]] || return 0
  shopt -q extdebug && had_extdebug=1
  ((had_extdebug)) || shopt -s extdebug
  read -r name line _ < <(declare -F "$_dot_hook_entry") || :
  if ((! had_extdebug)); then
    shopt -u extdebug
    if [[ $flags == *E* ]]; then set -E; else set +E; fi
    if [[ $flags == *T* ]]; then set -T; else set +T; fi
  fi
  # A lookup that found nothing (the hook unset its entry) cannot rule the
  # shape out, so the note is not trusted either.
  [[ -n $line && $_dot_hook_return_line != "$line" ]]
}

# Frames: 0 is this helper, 1 the returning function, 2 its caller.
_dot_hook_note_return() {
  _dot_hook_note '' "$1"
  _dot_hook_return_note=("${_dot_hook_noted[@]}")
  _dot_hook_return_site=${BASH_SOURCE[2]-}:${BASH_LINENO[1]-}
  _dot_hook_return_function=${FUNCNAME[1]-}
  _dot_hook_return_line=${BASH_LINENO[0]-}
}

_dot_hook_report_failure() {
  [[ $1 -ne 0 && ${#_dot_hook_failure[@]} -eq 5 ]] || return 0
  case $2 in
    exit | 'exit '*) [[ $2 == "${_dot_hook_failure[4]}" ]] || return 0 ;;
  esac
  printf '%s\0%s\0%s\0%s' "${_dot_hook_failure[@]:0:4}" \
    >"$_dot_hook_failure_file" 2>/dev/null || :
}

# Arm the traps before the extension file loads. The RETURN trap notes only
# an explicit `return` that can fail: `return N` other than a literal 0, or a
# bare `return` after a failing command. A function that falls off its end on
# a failing command has no return line to name, so ERR keeps reporting that
# command. Each trap body stays on one line: Bash adds a body's own line
# offset to the line it records for the interrupted command, so a call on a
# later body line would point below the `return` that fired it.
#
# Only the entry point is traced (`_dot_hook_trace`), not every function
# (`set -T`): functrace would also hand a hook's own function-local
# `trap ... RETURN` cleanup to every function that hook calls, firing it on
# the first nested return, and would run this trap on every return a hook
# makes. A failing `return` in a nested function is therefore reported at its
# call site in the entry point, which still names the failing path.
_dot_hook_notes_enable() {
  trap '_dot_hook_note_failure "$?" "$BASH_COMMAND" "${PIPESTATUS[@]}"' ERR
  # shellcheck disable=SC2154 # Assigned by the trap body itself.
  trap '_dot_hook_return_status=$?; if [[ $BASH_COMMAND == "return "[!0]* || ($BASH_COMMAND == return && $_dot_hook_return_status != 0) ]]; then _dot_hook_note_return "$BASH_COMMAND"; fi' RETURN
  trap '_dot_hook_report_failure "$?" "$BASH_COMMAND"' EXIT
  set -E
}

# Give the entry point the trace attribute so the RETURN trap fires when it
# returns. Deactivation never armed the traps, so it stays untraced.
_dot_hook_trace() {
  [[ $mode != deactivate ]] || return 0
  _dot_hook_entry=$1
  declare -ft "$1"
}

case $mode in
  merge | pre-sync | deactivate)
    # shellcheck source=log.sh
    . "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/log.sh"
    # shellcheck source=temp.sh
    . "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/temp.sh"
    # shellcheck source=merge-block.sh
    . "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/merge-block.sh"
    # shellcheck source=families.sh
    . "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/families.sh"
    # shellcheck source=merge-hooks.sh
    . "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/merge-hooks.sh"
    # shellcheck source=hook-api.sh
    . "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/hook-api.sh"
    # shellcheck disable=SC2034 # hook-api.sh reads it.
    _dot_hook_keeps_identity=1
    # Deactivation's coordinator reads no failure note, so it keeps the
    # historical trap-free environment.
    [[ $mode == deactivate ]] || _dot_hook_notes_enable
    if ! . "$script"; then
      printf 1 >"$result"
      exit 1
    fi
    entry=merge
    [[ $mode == pre-sync ]] && entry=prepare
    [[ $mode == deactivate ]] && entry=deactivate
    if ! declare -F "$entry" >/dev/null; then
      printf 0 >"$result"
      exit 1
    fi
    printf 1 >"$result"
    _dot_hook_phase=run
    _dot_hook_trace "$entry"
    "$entry"
    ;;
  doctor)
    # shellcheck source=doctor-api.sh
    . "$DOT_SOURCE_ROOT/lib/dot/public/hook-runtime-v1/doctor-api.sh"
    DOT_DOCTOR_RESULT_FILE=$result
    readonly DOT_DOCTOR_RESULT_FILE
    export DOT_DOCTOR_RESULT_FILE
    _dot_hook_notes_enable
    . "$script"
    if ! declare -F doctor >/dev/null; then
      printf 'dot: %s defines no doctor function\n' "${script##*/}" >&2
      exit 1
    fi
    _dot_hook_phase=run
    _dot_hook_trace doctor
    doctor
    ;;
esac
