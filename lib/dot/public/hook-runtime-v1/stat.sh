# shellcheck shell=bash
# File metadata for the hook runtime, read with as few programs as possible.
#
# Every hook of every update checks its files, and starting a program is the
# main cost of an update on macOS. Ask for all paths and all fields at once.

# Print FORMAT for each PATH, one line per path; symbolic links are not
# followed. Fails when any path cannot be read.
#
# macOS always ships BSD `stat` at this path, so name it there instead of
# letting the GNU spelling fail first on every call. The path also matters when
# a GNU `stat` comes first on PATH: it takes `-f` for "file system" and prints
# that to stdout before it fails.
#
# Args: $1 = GNU format, $2 = BSD format, $3..N = paths
_dot_stat() {
  # An inherited OSTYPE may lie, but only Linux has this directory.
  if [[ ${OSTYPE:-} == darwin* && ! -d /proc/self ]]; then
    /usr/bin/stat -f "$2" -- "${@:3}" 2>/dev/null && return
  fi
  command stat -c "$1" -- "${@:3}" 2>/dev/null ||
    command stat -f "$2" -- "${@:3}" 2>/dev/null
}
