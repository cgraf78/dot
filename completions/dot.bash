# shellcheck shell=bash
# Bash completion for dot. `tests/completion-test` compares the commands with
# `dot help` and the options with each command's own usage.

_dot() {
  local word="${COMP_WORDS[COMP_CWORD]}" choices=""

  COMPREPLY=()
  if ((COMP_CWORD == 1)); then
    choices="update pull fetch push status diff cron doctor test init help"
  else
    # The value of an option is free text.
    case "${COMP_WORDS[1]} ${COMP_WORDS[COMP_CWORD - 1]}" in
      "test -j" | "test --jobs" | "init --branch") return ;;
    esac
    case "${COMP_WORDS[1]}" in
      update | pull)
        choices="-f --force -v --verbose --quiet --cron -h --help"
        ;;
      doctor)
        choices="-h --help"
        ;;
      test)
        choices="-s --sequential -v --verbose -j --jobs -l --list -h --help"
        # Listing the suites reads the client's configuration, so ask only
        # when a name can follow.
        [[ $word == -* ]] || choices=$(command dot test --list 2>/dev/null)
        ;;
      init)
        choices="--branch --yes --status --rollback -h --help"
        ;;
    esac
  fi

  # Bash 3.2, which macOS ships, has no `mapfile`. Every choice is one word.
  # shellcheck disable=SC2207
  COMPREPLY=($(compgen -W "$choices" -- "$word"))
}

# Where nothing is offered, such as for the arguments that Git gets, complete
# file names as Bash does without this file.
complete -o default -F _dot dot
