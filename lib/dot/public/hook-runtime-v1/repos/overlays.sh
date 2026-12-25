# shellcheck shell=bash
# Read-only installed-link authority helpers exposed to hook API workers.

_overlay_link_target() {
  local rel=$1 name=$2 rest prefix=
  rest=$rel
  while [[ $rest == */* ]]; do
    rest=${rest#*/}
    prefix=../$prefix
  done
  REPLY=${prefix}.dotfiles-$name/home/$rel
}

if ! declare -F _dot_stat >/dev/null 2>&1; then
  # shellcheck source=../stat.sh
  . "${BASH_SOURCE[0]%/*}/../stat.sh" || return 1
fi

# Whether PATH is the caller's own regular file with a single name. Sets
# REPLY_MODE to its permission bits and REPLY_SIZE to its size.
_overlay_own_regular_file() {
  local path=$1 links
  REPLY_MODE='' REPLY_SIZE=''
  [[ -f $path && ! -L $path && -O $path ]] || return 1
  read -r REPLY_MODE links REPLY_SIZE < \
    <(_dot_stat '%a %h %s' '%Lp %l %z' "$path") || return 1
  [[ $links == 1 ]]
}

_overlay_private_regular_file() {
  local REPLY_MODE REPLY_SIZE
  _overlay_own_regular_file "$1" && _overlay_private_mode "$REPLY_MODE"
}

_overlay_private_mode() {
  [[ -n $1 && $1 != *[!0-7]* ]] && (((8#$1 & 077) == 0))
}

_overlay_parse_manifest_record() {
  local line=$1 rel owner target remainder
  [[ $line == *$'\t'* ]] || return 1
  rel=${line%%$'\t'*}
  remainder=${line#*$'\t'}
  if [[ $remainder == *$'\t'* ]]; then
    owner=${remainder%%$'\t'*}
    target=${remainder#*$'\t'}
    [[ $target != *$'\t'* && -n $target ]] || return 1
  else
    owner=$remainder
    _overlay_link_target "$rel" "$owner"
    target=$REPLY
  fi
  case $rel in
    '' | /* | . | .. | ./* | ../* | */./* | */../* | */. | */.. | */ | *//*)
      return 1
      ;;
  esac
  case $owner in
    '' | . | .. | */*) return 1 ;;
  esac
  [[ $target != *$'\r'* && $target != *$'\n'* ]] || return 1
  REPLY_REL=$rel
  REPLY_OWNER=$owner
  REPLY_TARGET=$target
}

# Whether every record of the manifest PATH is valid and PATH is as private as
# its records require. Sets REPLY_MANIFEST to the text that was checked.
_overlay_manifest_safe() {
  local path=$1 line exact_targets=0 REPLY_MODE REPLY_SIZE || return 1
  # shellcheck disable=SC2034 # Parser publishes these globals for validation.
  local REPLY_REL REPLY_OWNER REPLY_TARGET
  REPLY_MANIFEST=
  _overlay_own_regular_file "$path" || return 1
  # `read -d ''` would keep the final newlines, but takes ten times as long.
  REPLY_MANIFEST=$(<"$path")$'\n' || return 1
  # Bash repeats its warning about a locale that is not installed when LC_ALL
  # returns to it; the caller's own start has shown it already.
  if _overlay_manifest_text_valid "$REPLY_MANIFEST" "$REPLY_SIZE" 2>/dev/null; then
    exact_targets=1
  else
    while IFS= read -r line || [[ -n $line ]]; do
      _overlay_parse_manifest_record "$line" || return 1
      [[ ${line#*$'\t'} != *$'\t'* ]] || exact_targets=1
    done <"$path"
  fi
  [[ $exact_targets -eq 0 ]] || _overlay_private_mode "$REPLY_MODE"
}

# Whether the manifest text $1, of a file with $2 bytes, has only lines
# `LINK<TAB>OWNER<TAB>TARGET` that _overlay_parse_manifest_record accepts. A
# manifest has a thousand records, and every hook checks it for each file it
# loads from an overlay, so parsing them one by one took most of the time of a
# hook. This looks for anything else in all of them at once. It may reject a good
# manifest, never accept a bad one: the caller then parses each record.
_overlay_manifest_text_valid() {
  # Bytes, not characters: no byte may escape the classes below.
  local LC_ALL=C _dot_text=$'\n'$1 _dot_cell=$'[^\t\n]*' _dot_unusual || return 1
  # A file that does not end in exactly one newline.
  ((${#1} == $2)) || return 1
  _dot_unusual=$'\r|\n[/\t]'                                             # an absolute or empty link
  _dot_unusual+=$'|\n([^\t\n]*/)?[.][.]?[/\t]'                           # a `.` or `..` in the link
  _dot_unusual+=$'|\n'$_dot_cell$'/[/\t]'                                # an empty part of the link
  _dot_unusual+=$'|\n'$_dot_cell$'\t([.]?[.]?\t|'$_dot_cell/')'          # an odd owner
  _dot_unusual+=$'|\n('$_dot_cell$'\t)?'$_dot_cell$'\n'                  # no owner or no target field
  _dot_unusual+=$'|\n'$_dot_cell$'\t'$_dot_cell$'\t(\n|'$_dot_cell$'\t)' # an empty target, more fields
  [[ ! $_dot_text =~ $_dot_unusual ]] || return 1
  # A regex engine that gives up also reports no match. Trust "nothing found"
  # only from one that still finds a fault behind the same text.
  [[ $_dot_text$'\r' =~ $_dot_unusual ]]
}
