# shellcheck shell=bash
# Public extension API 1 helpers loaded into isolated hook workers.

if ! declare -F _dot_extension_file_validate >/dev/null 2>&1; then
  # shellcheck source=extension-trust.sh
  . "${BASH_SOURCE[0]%/*}/extension-trust.sh"
fi

dot_hook_file() {
  local relative=${1:-} path

  [[ $# -eq 1 ]] || return 2
  case $relative in
    '' | /* | . | .. | ./* | ../* | */./* | */../* | */. | */.. | */ | *//* | *$'\n'* | *$'\r'*)
      return 2
      ;;
  esac
  path=$DOT_EXTENSIONS_DIR/$relative
  _dot_extension_file_validate "$path" || return 1
  REPLY=$path
}

dot_hook_source() {
  local _dot_hook_source_relative=${1:-} _dot_hook_source_path

  [[ $# -eq 1 ]] || return 2
  dot_hook_file "$_dot_hook_source_relative" || return 1
  _dot_hook_source_path=$REPLY
  readonly _dot_hook_source_relative _dot_hook_source_path
  # Support code shares the worker's global scope, but it must observe the same
  # empty positional-parameter baseline as the entry hook. Top-level `local`
  # remains inappropriate in sourced support modules because the loader itself
  # is necessarily a function.
  set --
  # shellcheck source=/dev/null
  . "$_dot_hook_source_path" || return 1
}

dot_hook_family() {
  [[ $# -eq 1 ]] || return 2
  _merge_hook_family "$1"
}

dot_hook_family_files() {
  [[ $# -eq 1 ]] || return 2
  _merge_hook_family_files "$1"
}

dot_hook_family_files_matching() {
  [[ $# -ge 1 ]] || return 2
  _merge_hook_family_files_matching "$@"
}

dot_hook_family_relpath() {
  [[ $# -eq 2 ]] || return 2
  _merge_hook_family_relpath "$@"
}

dot_hook_family_marker_name() {
  local relative

  [[ $# -eq 2 ]] || return 2
  relative=$(_merge_hook_family_relpath "$1" "$2") || return
  printf '%s\n' "${relative//\//_}"
}

dot_family_relpath() {
  [[ $# -eq 2 ]] || return 2
  _merge_hook_family_relpath "$1" "$2"
}

dot_expand_home() {
  [[ $# -eq 1 ]] || return 2
  _merge_hook_expand_home "$1"
}

dot_sibling_tmp_for() {
  [[ $# -eq 1 ]] || return 2
  _dot_sibling_tmp_for "$1"
}

dot_write_text_if_changed() {
  [[ $# -eq 2 ]] || return 2
  _merge_hook_write_text_if_changed "$1" "$2"
}

dot_commit_tmp() {
  [[ $# -eq 2 ]] || return 2
  _merge_hook_commit_tmp "$1" "$2"
}

dot_file_generation() {
  [[ $# -eq 1 ]] || return 2
  _dot_file_generation "$1"
}

dot_commit_tmp_if_generation() {
  [[ $# -eq 3 ]] || return 2
  _dot_commit_tmp_if_generation "$1" "$2" "$3"
}

dot_remove_if_generation() {
  [[ $# -eq 2 ]] || return 2
  _dot_remove_if_generation "$1" "$2"
}

dot_json_available() {
  [[ $# -eq 0 ]] || return 2
  _merge_hook_jq_available
}

dot_json_layer() {
  [[ $# -eq 4 ]] || return 2
  _merge_hook_jq_layer "$@"
}

dot_managed_block_build() {
  [[ $# -eq 3 ]] || return 2
  _mb_build "$@"
}

dot_managed_block_strip() {
  [[ $# -eq 2 ]] || return 2
  _mb_strip "$@"
}

dot_managed_block_strip_family() {
  [[ $# -eq 2 ]] || return 2
  _mb_strip_family "$@"
}

dot_managed_block_merge() {
  [[ $# -ge 1 ]] || return 2
  _mb_merge "$@"
}

dot_managed_block_merge_family() {
  [[ $# -ge 2 ]] || return 2
  _mb_merge_family "$@"
}

dot_tool_present() {
  [[ $# -eq 1 ]] || return 2
  [[ -n $1 ]] || return 2
  case $1 in
    */*) [[ -e $1 ]] ;;
    *) command -v "$1" >/dev/null 2>&1 ;;
  esac
}

# ASCII lowercase without case-modification expansion, which needs Bash 4
# while this payload still runs under 3.2. Callers pass platform names,
# hostnames, and match specs, all ASCII by contract. The result lands in
# REPLY so the common all-lowercase input costs no fork at all; values
# with uppercase take one `tr`. The letter list is explicit (not a
# range) so no locale can misread the guard.
_dot_hook_lower() {
  local value=${1:-}
  case $value in
    *A* | *B* | *C* | *D* | *E* | *F* | *G* | *H* | *I* | *J* | *K* | \
      *L* | *M* | *N* | *O* | *P* | *Q* | *R* | *S* | *T* | *U* | *V* | \
      *W* | *X* | *Y* | *Z*)
      REPLY=$(printf '%s' "$value" | tr '[:upper:]' '[:lower:]')
      ;;
    *) REPLY=$value ;;
  esac
}

# The platform and host name found last, each with the inputs it was found for.
# A hook asks once per fragment line, and every answer took three programs.
# Only a worker keeps them: it ends with its hook, while a test that loads this
# file may change what its `uname` prints. Assigned at source time so the
# environment cannot seed them.
_dot_hook_keeps_identity=
_dot_hook_platform_found=
_dot_hook_platform_key=
_dot_hook_host_found=
_dot_hook_host_key=

# Set REPLY to what an answer depends on, or fail when it cannot be kept: a
# hook that defines its own `uname` may change the answer at any time.
_dot_hook_identity_key() {
  [[ -n $_dot_hook_keeps_identity ]] || return 1
  ! declare -F uname >/dev/null && ! declare -F grep >/dev/null || return 1
  REPLY="$PATH|${WSL_DISTRO_NAME:-}|${WSL_INTEROP:-}"
}

# Set REPLY to this machine's platform name.
_dot_hook_platform() {
  local value _dot_hook_key=

  if _dot_hook_identity_key; then
    _dot_hook_key=$REPLY
    if [[ -n $_dot_hook_platform_found && $_dot_hook_key == "$_dot_hook_platform_key" ]]; then
      REPLY=$_dot_hook_platform_found
      return
    fi
  fi
  if [[ -n ${WSL_DISTRO_NAME:-} || -n ${WSL_INTEROP:-} ]] ||
    { [[ -r /proc/sys/kernel/osrelease ]] &&
      grep -qi microsoft /proc/sys/kernel/osrelease; }; then
    REPLY=wsl
  else
    value=$(uname -s 2>/dev/null) || return 1
    _dot_hook_lower "$value"
    [[ $REPLY != darwin ]] || REPLY=macos
  fi
  if [[ -n $_dot_hook_key ]]; then
    _dot_hook_platform_found=$REPLY
    _dot_hook_platform_key=$_dot_hook_key
  fi
}

# Set REPLY to the kernel host name cut at its first dot: what the engine reads
# through gethostname(2), so hooks and profile selection agree on every host,
# including minimal images that ship no `hostname` binary.
_dot_hook_host() {
  local value _dot_hook_key=

  if _dot_hook_identity_key; then
    _dot_hook_key=$REPLY
    if [[ -n $_dot_hook_host_found && $_dot_hook_key == "$_dot_hook_host_key" ]]; then
      REPLY=$_dot_hook_host_found
      return
    fi
  fi
  value=$(uname -n 2>/dev/null) || return 1
  _dot_hook_lower "${value%%.*}"
  if [[ -n $_dot_hook_key ]]; then
    _dot_hook_host_found=$REPLY
    _dot_hook_host_key=$_dot_hook_key
  fi
}

_dot_hook_match_specs() {
  local spec=$1 case_mode=$2 item normalized current
  local has_include=false
  local -a items=() current_values=()

  shift 2
  current_values=("$@")

  [[ -n $spec ]] || return 0
  IFS=, read -r -a items <<<"$spec"
  for item in "${items[@]}"; do
    [[ -n $item ]] || continue
    if [[ $case_mode == lowercase ]]; then
      _dot_hook_lower "$item"
      normalized=$REPLY
    else
      normalized=$item
    fi
    [[ $normalized == '!'* ]] || has_include=true
    for current in "${current_values[@]}"; do
      [[ $normalized == "!$current" ]] && return 1
    done
  done
  [[ $has_include == false ]] && return 0
  for item in "${items[@]}"; do
    [[ -n $item ]] || continue
    if [[ $case_mode == lowercase ]]; then
      _dot_hook_lower "$item"
      item=$REPLY
    fi
    for current in "${current_values[@]}"; do
      [[ $item == "$current" ]] && return 0
    done
  done
  return 1
}

dot_hook_platform_match() {
  local platform REPLY

  [[ $# -eq 1 ]] || return 2
  _dot_hook_platform || return 1
  platform=$REPLY
  if [[ -n ${PREFIX:-} && $PREFIX == */com.termux/* ]]; then
    _dot_hook_match_specs "$1" exact "$platform" android
  else
    _dot_hook_match_specs "$1" exact "$platform"
  fi
}

dot_hook_host_match() {
  local host REPLY

  [[ $# -eq 1 ]] || return 2
  _dot_hook_host || return 1
  host=$REPLY
  _dot_hook_match_specs "$1" lowercase "$host"
}

dot_hook_log() {
  _log "$@"
}

dot_hook_warn() {
  _warn "$@"
}
