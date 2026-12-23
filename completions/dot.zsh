#compdef dot

# Zsh completion for dot. `tests/completion-test` compares the commands with
# `dot help` and the options with each command's own usage.

# Listing the suites reads the client's configuration, so only when a name can
# follow. `_arguments` also asks while an option is being typed.
_dot_suites() {
  local -a suites
  [[ $PREFIX != -* ]] || return 1
  suites=(${(f)"$(command dot test --list 2>/dev/null)"})
  compadd "$@" -a suites
}

_dot() {
  local -a commands
  commands=(
    'update:Converge the base repository, overlays, hooks, and provider'
    'pull:Alias for update'
    'fetch:Fetch the base repository and active Git overlays'
    'push:Push the base repository and active Git overlays'
    'status:Show base and overlay status'
    'diff:Show base and overlay differences'
    'cron:Show the installed user crontab'
    'doctor:Run core and configured extension health checks'
    'test:Run configured tests; provider suite is opt-in'
    'init:Initialize or resume a client dotfiles repository'
    'help:Show this command summary'
  )

  if ((CURRENT == 2)); then
    _describe -t commands 'dot command' commands
    return
  fi

  # The rest of the line is parsed as the command's own. Without `-s`, because
  # dot does not take joined options such as `-fv`.
  local command="$words[2]"
  shift words
  ((CURRENT--))
  case "$command" in
    update | pull)
      _arguments \
        '(-f --force)'{-f,--force}'[re-check every dependency now]' \
        '(-v --verbose --quiet)'{-v,--verbose}'[show detailed progress]' \
        '(-v --verbose)--quiet[suppress progress output]' \
        '--cron[unattended mode, implies --quiet]' \
        '(- *)'{-h,--help}'[show usage]'
      ;;
    doctor)
      _arguments '(- *)'{-h,--help}'[show usage]'
      ;;
    test)
      _arguments \
        '(-s --sequential -j --jobs)'{-s,--sequential}'[run one suite at a time]' \
        '(-v --verbose)'{-v,--verbose}'[show the output of every suite]' \
        '(-j --jobs -s --sequential)'{-j,--jobs}'[run this many suites at once]:number of jobs' \
        '(- *)'{-l,--list}'[list the suites]' \
        '(- *)'{-h,--help}'[show usage]' \
        '*:suite:_dot_suites'
      ;;
    init)
      _arguments \
        '--branch[branch to check out]:branch' \
        '--yes[do not ask for confirmation]' \
        '(- : *)--status[show the state of the initialization]' \
        '(- : *)--rollback[undo an unfinished initialization]' \
        '(- : *)'{-h,--help}'[show usage]' \
        '1:repository URL:_urls'
      ;;
    fetch | push | status | diff)
      # Git gets these arguments.
      _default
      ;;
  esac
}

_dot "$@"
