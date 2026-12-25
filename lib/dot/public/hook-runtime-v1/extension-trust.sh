# shellcheck shell=bash
# Shared trust checks for executable extension entry points and support files.
# Each file costs one `stat` for itself and all directories above it.
# The overlay manifest, link-target, and checkout identity functions are the
# canonical read-only implementations from repos/config.sh and
# repos/overlays.sh. Workers retain only that small whitelist, so authorization
# cannot drift from publication while mutation/coordinator internals stay out
# of the client process.

# Overlay checkouts whose Git identity this worker already verified, as
# newline-framed `name|path|url` records. Assigned at source time so the
# environment cannot seed it.
_dot_extension_verified_checkouts=$'\n'

if ! declare -F _dot_stat >/dev/null 2>&1; then
  # shellcheck source=stat.sh
  . "${BASH_SOURCE[0]%/*}/stat.sh" || return 1
fi

# The checks below run inside a hook, which may have declared a variable
# readonly. Bash then ignores a `local` of the same name and keeps the hook's
# value, so every local that a decision depends on has a private name, and a
# failed declaration refuses the file.

# Whether the caller owns every PATH and nobody else can write to it. One
# `stat` answers for all of them, so callers collect the directories on the way
# to a file and ask once. Sets _dot_trust_links to the link count of the last
# PATH.
# shellcheck disable=SC2034 # _dot_extension_file_private reads _dot_trust_links.
_dot_extension_paths_private() {
  local _dot_trust_output _dot_trust_uid _dot_trust_mode _dot_trust_seen \
    _dot_trust_count=0 || return 1

  _dot_trust_output=$(_dot_stat '%u %a %h' '%u %Lp %l' "$@") || return 1
  while read -r _dot_trust_uid _dot_trust_mode _dot_trust_seen; do
    [[ $_dot_trust_uid == "$EUID" && -n $_dot_trust_mode &&
      $_dot_trust_mode != *[!0-7]* ]] || return 1
    (((8#$_dot_trust_mode & 022) == 0)) || return 1
    _dot_trust_links=$_dot_trust_seen
    _dot_trust_count=$((_dot_trust_count + 1))
  done <<<"$_dot_trust_output"
  # A path without its own line was not checked.
  ((_dot_trust_count == $#))
}

# Whether FILE is a regular file with a single name and, like all the caller's
# `_dot_trust_directories`, private to the caller.
_dot_extension_file_private() {
  local _dot_trust_file=$1 _dot_trust_links='' _dot_trust_directory || return 1

  [[ -f $_dot_trust_file && ! -L $_dot_trust_file ]] || return 1
  _dot_extension_paths_private "${_dot_trust_directories[@]}" "$_dot_trust_file" ||
    return 1
  [[ $_dot_trust_links == 1 ]] || return 1

  # The types were read before the answer that nobody else can change them, so
  # look again: a directory swapped for a link in between must not pass. `-O`
  # asks the kernel who we are, where EUID may come from the environment.
  for _dot_trust_directory in "${_dot_trust_directories[@]}"; do
    [[ -d $_dot_trust_directory && ! -L $_dot_trust_directory &&
      -O $_dot_trust_directory ]] || return 1
  done
  [[ -f $_dot_trust_file && ! -L $_dot_trust_file && -O $_dot_trust_file ]]
}

# Append ROOT and every directory between it and PATH to the caller's
# `_dot_trust_directories`, or fail when one of them is missing or a symbolic link. The
# caller still has to check that they are private.
_dot_extension_collect_directories() {
  local root=$1 path=$2 relative component current
  local -a components=() || return 1

  [[ -d $root && ! -L $root ]] || return 1
  _dot_trust_directories+=("$root")
  case $path in
    "$root"/*) relative=${path#"$root"/} ;;
    *) return 1 ;;
  esac
  [[ $relative == */* ]] || return 0
  IFS=/ read -r -a components <<<"${relative%/*}"
  current=$root
  for component in "${components[@]}"; do
    current=$current/$component
    [[ -d $current && ! -L $current ]] || return 1
    _dot_trust_directories+=("$current")
  done
}

# The same for a PATH below the extension root, both spelled without `.`, `..`,
# or doubled slashes.
_dot_extension_collect_parents() {
  local path=$1 root=${DOT_EXTENSIONS_DIR:-}

  case $root in
    '' | / | */ | *//* | */./* | */. | */../* | */.. | *$'\n'* | *$'\r'*)
      return 1
      ;;
    /*) ;;
    *) return 1 ;;
  esac
  case ${path#"$root"/} in
    '' | /* | . | .. | ./* | ../* | */./* | */../* | */. | */.. | */ | *//* | *$'\n'* | *$'\r'*)
      return 1
      ;;
  esac
  _dot_extension_collect_directories "$root" "$path"
}

# Set the caller's `_dot_trust_records` to the first record of the link REL in
# REPLY_MANIFEST, if there is one. Bytes, not characters: in a UTF-8 locale the
# pattern would pass over a record with an invalid byte, which the parser must
# see and refuse. Callers discard stderr, where Bash repeats its warning about a
# locale that is not installed when LC_ALL returns to it.
_dot_extension_first_record() {
  local LC_ALL=C || return 1

  [[ ! $'\n'$REPLY_MANIFEST =~ $'\n'("$1"$'\t'[^$'\n']*)$'\n' ]] ||
    _dot_trust_records=${BASH_REMATCH[1]}$'\n'
}

# Whether the linked file PATH belongs to an active overlay. Sets REPLY to the
# real file and appends the overlay's directories above it to `_dot_trust_directories`,
# which the caller still has to check.
_dot_extension_symlink_authorized() {
  local path=$1 rel line owner='' target='' entry name overlay_path url sync verified
  local source_root resolved expected _dot_trust_link _dot_trust_records='' ||
    return 1
  # shellcheck disable=SC2034 # The record parser also sets REPLY_REL.
  local REPLY_REL REPLY_OWNER REPLY_TARGET REPLY_MANIFEST || return 1

  if [[ $HOME == / ]]; then
    case $path in
      /*) rel=${path#/} ;;
      *) return 1 ;;
    esac
  else
    case $path in
      "$HOME"/*) rel=${path#"$HOME"/} ;;
      *) return 1 ;;
    esac
  fi
  [[ -L $path && -f ${DOT_OVERLAY_MANIFEST:-} ]] || return 1
  _overlay_manifest_safe "$DOT_OVERLAY_MANIFEST" || return 1
  _dot_trust_link=$(command readlink "$path") || return 1
  # Nearly always the first record of this link is the one. Otherwise go through
  # all of them.
  _dot_extension_first_record "$rel" 2>/dev/null || :
  _dot_trust_records+=$REPLY_MANIFEST
  while IFS= read -r line; do
    [[ $line == "$rel"$'\t'* ]] || continue
    _overlay_parse_manifest_record "$line" || return 1
    if [[ $_dot_trust_link == "$REPLY_TARGET" ]]; then
      owner=$REPLY_OWNER
      target=$REPLY_TARGET
      break
    fi
  done <<<"$_dot_trust_records"
  [[ -n $owner && -n $target ]] || return 1

  # A private manifest records prior ownership; only a currently active,
  # identity-matching Git checkout may still supply executable extension code.
  for entry in "${OVERLAYS[@]+"${OVERLAYS[@]}"}"; do
    IFS='|' read -r name overlay_path url _ _ sync <<<"$entry"
    [[ $name == "$owner" ]] || continue
    sync=${sync:-git}
    [[ $sync == git ]] || return 1
    # The identity probe costs two Git processes, and an extension that
    # sources several support files from one overlay used to pay them for
    # every file. Verify each checkout once per worker; the caller still
    # checks the owner and mode of every directory for every file.
    verified=$name'|'$overlay_path'|'$url$'\n'
    case $_dot_extension_verified_checkouts in
      *$'\n'"$verified"*) ;;
      *)
        _overlay_checkout_matches "$overlay_path" "$url" || return 1
        _dot_extension_verified_checkouts+=$verified
        ;;
    esac
    [[ -d $overlay_path && ! -L $overlay_path ]] || return 1
    [[ -d $overlay_path/home && ! -L $overlay_path/home ]] || return 1
    _dot_trust_directories+=("$overlay_path" "$overlay_path/home")
    _overlay_link_target "$rel" "$owner"
    expected=$REPLY
    [[ $target == "$expected" ]] || return 1
    source_root=$(cd -P -- "$overlay_path/home" 2>/dev/null && pwd -P) ||
      return 1
    resolved=$(command realpath "$path" 2>/dev/null) || return 1
    case $resolved in
      "$source_root"/*)
        _dot_extension_collect_directories "$source_root" "$resolved" ||
          return 1
        REPLY=$resolved
        return 0
        ;;
      *) return 1 ;;
    esac
  done
  return 1
}

_dot_extension_file_validate() {
  local path=$1 resolved REPLY
  local -a _dot_trust_directories=() || return 1

  _dot_extension_collect_parents "$path" || return 1
  [[ -r $path ]] || return 1
  if [[ -L $path ]]; then
    _dot_extension_symlink_authorized "$path" || return 1
    resolved=$REPLY
  else
    [[ -f $path ]] || return 1
    resolved=$path
  fi
  _dot_extension_file_private "$resolved"
}

# Validate the one repository-owned lifecycle entry point that is deliberately
# not linked into HOME. A retiring overlay is no longer active, so its saved
# Git identity is the authority; accepting extension-dir symlinks here would
# let the new profile silently replace the cleanup code for the old one.
_dot_profile_deactivation_validate() {
  local record=${1:-} script=${2:-}
  local name path url _descriptor _optional sync
  local -a _dot_trust_directories=() || return 1

  [[ $# -eq 2 ]] || return 2
  _dot_overlay_record_validate "$record" || return 1
  IFS='|' read -r name path url _descriptor _optional sync <<<"$record"
  [[ $sync == git && $path == "$HOME/.dotfiles-$name" ]] || return 1
  [[ $script == "$path/dot/profile-deactivate" ]] || return 1
  _overlay_checkout_matches "$path" "$url" || return 1
  _dot_extension_collect_directories "$path" "$script" || return 1
  _dot_extension_file_private "$script"
}

# Resolve a support file from the already validated retiring checkout. The
# worker publishes the checkout root as readonly state only after validating
# the saved Git identity and fixed deactivation entry point.
dot_retiring_overlay_file() {
  local relative=${1:-} root=${DOT_RETIRING_OVERLAY_ROOT:-} path
  local -a _dot_trust_directories=() || return 1

  [[ $# -eq 1 ]] || return 2
  case $relative in
    '' | /* | . | .. | ./* | ../* | */./* | */../* | */. | */.. | */ | \
      *//* | *$'\n'* | *$'\r'*)
      return 2
      ;;
  esac
  [[ -n $root && -d $root && ! -L $root ]] || return 1
  path=$root/$relative
  _dot_extension_collect_directories "$root" "$path" || return 1
  [[ -r $path ]] || return 1
  _dot_extension_file_private "$path" || return 1
  REPLY=$path
}
