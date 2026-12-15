#!/bin/bash
# Sourced helper. macOS ships no coreutils `timeout`, so bound a long-running
# command by hand: run it in the background and kill it if it overruns.
#
# Returns 124 when the limit was hit, otherwise the command's own exit status.

_run_bounded_cleanup() {
  local sig_exit=$1 pid=$2 previous_job=$3 last_job cleanup_attempt
  trap '' TERM INT HUP
  set +e
  set +m
  if [ -z "$pid" ]; then
    last_job=$(set +u; printf '%s' "$!")
    if [ "$last_job" != "$previous_job" ]; then
      pid=$last_job
    fi
  fi
  if [ -n "$pid" ]; then
    kill -TERM -- "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
    if ! kill -KILL -- "-$pid" 2>/dev/null &&
       ! kill -KILL "$pid" 2>/dev/null &&
       kill -0 "$pid" 2>/dev/null; then
      echo "##[error]Could not terminate bounded process group $pid" >&2
      exit "$sig_exit"
    fi
    wait "$pid" 2>/dev/null || true
    for cleanup_attempt in 1 2 3 4 5; do
      if ! kill -0 -- "-$pid" 2>/dev/null; then
        break
      fi
      sleep 0.1 || true
    done
    if kill -0 -- "-$pid" 2>/dev/null; then
      echo "##[error]Bounded process group $pid did not terminate" >&2
    fi
  fi
  exit "$sig_exit"
}

_run_bounded_validate_positive_seconds() {
  local name=$1 value=$2
  # Bash 3.2 requires unquoted regexes in [[ =~ ]]. Reject empty, zero,
  # leading-zero integers, negative, non-numeric, or multiline values.
  if [[ $value == *$'\n'* ]] \
      || [[ ! $value =~ ^(0\.[0-9]+|[1-9][0-9]*(\.[0-9]+)?)$ ]] \
      || [[ ! $value =~ [1-9] ]]; then
    echo "##[error]$name must be a positive number of seconds, got '$value'" >&2
    return 2
  fi
}

run_bounded() {
  local limit=$1 pid='' deadline result='' previous_term previous_int previous_hup previous_job
  local poll_interval="${RUN_BOUNDED_POLL_SECONDS-2}"
  local kill_grace="${RUN_BOUNDED_KILL_GRACE_SECONDS-5}"
  _run_bounded_validate_positive_seconds RUN_BOUNDED_POLL_SECONDS "$poll_interval" || return $?
  _run_bounded_validate_positive_seconds RUN_BOUNDED_KILL_GRACE_SECONDS "$kill_grace" || return $?
  shift
  previous_term=$(trap -p TERM)
  previous_int=$(trap -p INT)
  previous_hup=$(trap -p HUP)
  # Bash 3.2 treats an unset $! as an error under nounset, even with :-.
  previous_job=$(set +u; printf '%s' "$!")
  # A parent may cancel this shell while the bounded command is in a separate
  # process group. Stop that group before exiting instead of orphaning it.
  trap '_run_bounded_cleanup 143 "$pid" "$previous_job"' TERM
  trap '_run_bounded_cleanup 130 "$pid" "$previous_job"' INT
  trap '_run_bounded_cleanup 129 "$pid" "$previous_job"' HUP
  # Job control gives the child its own process group. Signalling only the direct
  # child leaves grandchildren (limactl, qemu, docker) alive holding the task's
  # stdout, which hangs the pipeline step even after the timeout fires.
  deadline=$(($(date +%s) + limit))
  set -m
  "$@" &
  pid=$!
  set +m
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$(date +%s)" -ge "$deadline" ]; then
      echo "##[warning]'$1' exceeded ${limit}s — terminating"
      kill -TERM -- "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
      sleep "$kill_grace"
      kill -KILL -- "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
      result=124
      break
    fi
    sleep "$poll_interval"
  done
  if [ -z "$result" ]; then
    if wait "$pid"; then result=0; else result=$?; fi
  fi
  if [ -n "$previous_term" ]; then
    eval "$previous_term"
  else
    trap - TERM
  fi
  if [ -n "$previous_int" ]; then
    eval "$previous_int"
  else
    trap - INT
  fi
  if [ -n "$previous_hup" ]; then
    eval "$previous_hup"
  else
    trap - HUP
  fi
  return "$result"
}
