#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# Pulls and starts the Linux x64 SQL Server test container for
# build-template-container.yml. Splitting `pull` and `start` lets the job
# overlap the MCR image pull (via background-step.sh) with SQL-free build,
# Clippy, and format steps, then start the container with `--pull=never` and
# wait for a verified `SELECT 1` readiness probe right before SQL tests run.
#
# Usage:
#   start-sql-server-linux.sh pull
#   start-sql-server-linux.sh start
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=.pipeline/scripts/run-bounded.sh
. "$SCRIPT_DIR/run-bounded.sh"

usage() {
  echo "usage: $0 pull" >&2
  echo "       $0 start" >&2
  exit 2
}

require_non_empty() {
  local name=$1 value=$2
  if [ -z "$value" ]; then
    echo "##[error]$name must be non-empty" >&2
    exit 2
  fi
}

require_positive_int() {
  local name=$1 value=$2
  if [[ ! "$value" =~ ^[1-9][0-9]*$ ]]; then
    echo "##[error]$name must be a positive integer, got '$value'" >&2
    exit 2
  fi
}

require_non_negative_int() {
  local name=$1 value=$2
  if [[ ! "$value" =~ ^(0|[1-9][0-9]*)$ ]]; then
    echo "##[error]$name must be a non-negative integer, got '$value'" >&2
    exit 2
  fi
}

[ $# -eq 1 ] || usage
action=$1

SQL_IMAGE=${SQL_IMAGE:-mcr.microsoft.com/mssql/server:2025-latest}
SQL_CONTAINER=${SQL_CONTAINER:-sqlserver}
# Stopped placeholder container created immediately after `pull` so intervening
# `docker-cargo-run.sh` disk-pressure prunes (`docker image prune -af`) cannot
# delete the pulled SQL image before `start` launches with `--pull=never`.
SQL_IMAGE_HOLD_CONTAINER=${SQL_IMAGE_HOLD_CONTAINER:-${SQL_CONTAINER}-image-hold}
SQL_NETWORK=${SQL_NETWORK:-testnet}
SQL_HOSTNAME=${SQL_HOSTNAME:-sql1}
SQL_HOST_PORT=${SQL_HOST_PORT:-1433}
SQL_WORKSPACE=${SQL_WORKSPACE:-$PWD}

# Sized above the slowest observed healthy MCR pull on Build_Linux (1416s in
# build 199764) so slow registry transfers finish while hung pulls still fail
# inside the 90-minute job budget.
PULL_BUDGET_SECONDS=${PULL_BUDGET_SECONDS:-1800}
MAX_PULL_ATTEMPTS=${MAX_PULL_ATTEMPTS:-5}
MIN_PULL_ATTEMPT_SECONDS=${MIN_PULL_ATTEMPT_SECONDS:-30}
PULL_RETRY_DELAY_SECONDS=${PULL_RETRY_DELAY_SECONDS:-10}

# Readiness, launch, diagnostic, and cleanup bounds for starting the pulled image.
READY_TIMEOUT_SECONDS=${READY_TIMEOUT_SECONDS:-180}
MAX_START_ATTEMPTS=${MAX_START_ATTEMPTS:-2}
START_BUDGET_SECONDS=${START_BUDGET_SECONDS:-390}
PROBE_LOGIN_TIMEOUT_SECONDS=${PROBE_LOGIN_TIMEOUT_SECONDS:-5}
PROBE_EXEC_TIMEOUT_SECONDS=${PROBE_EXEC_TIMEOUT_SECONDS:-30}
PROBE_INTERVAL_SECONDS=${PROBE_INTERVAL_SECONDS:-2}
DOCKER_OP_TIMEOUT_SECONDS=${DOCKER_OP_TIMEOUT_SECONDS:-30}
DIAGNOSTICS_TIMEOUT_SECONDS=${DIAGNOSTICS_TIMEOUT_SECONDS:-15}
CLEANUP_TIMEOUT_SECONDS=${CLEANUP_TIMEOUT_SECONDS:-15}

START_TIME=$(date +%s)
INSPECT_FILE=""
cleanup_temp_files() {
  if [ -n "${INSPECT_FILE:-}" ]; then
    rm -f "$INSPECT_FILE"
  fi
}
trap cleanup_temp_files EXIT

elapsed() { echo $(($(date +%s) - START_TIME)); }
remaining_seconds() { echo $(($1 - $(date +%s))); }
min_int() { if [ "$1" -lt "$2" ]; then echo "$1"; else echo "$2"; fi; }

bounded_rm() {
  local container=$1
  run_bounded "$CLEANUP_TIMEOUT_SECONDS" docker rm --force "$container" >/dev/null 2>&1 || true
}

validate_hold_container() {
  require_non_empty SQL_CONTAINER "$SQL_CONTAINER"
  require_non_empty SQL_IMAGE_HOLD_CONTAINER "$SQL_IMAGE_HOLD_CONTAINER"
  if [ "$SQL_IMAGE_HOLD_CONTAINER" = "$SQL_CONTAINER" ]; then
    echo "##[error]SQL_IMAGE_HOLD_CONTAINER must differ from SQL_CONTAINER" >&2
    exit 2
  fi
}

pull_image() {
  require_non_empty SQL_IMAGE "$SQL_IMAGE"
  validate_hold_container
  require_positive_int PULL_BUDGET_SECONDS "$PULL_BUDGET_SECONDS"
  require_positive_int MAX_PULL_ATTEMPTS "$MAX_PULL_ATTEMPTS"
  require_positive_int MIN_PULL_ATTEMPT_SECONDS "$MIN_PULL_ATTEMPT_SECONDS"
  require_non_negative_int PULL_RETRY_DELAY_SECONDS "$PULL_RETRY_DELAY_SECONDS"
  require_positive_int DOCKER_OP_TIMEOUT_SECONDS "$DOCKER_OP_TIMEOUT_SECONDS"
  require_positive_int CLEANUP_TIMEOUT_SECONDS "$CLEANUP_TIMEOUT_SECONDS"

  local deadline=$((START_TIME + PULL_BUDGET_SECONDS)) attempt=0 left rc pin_timeout
  while [ "$attempt" -lt "$MAX_PULL_ATTEMPTS" ]; do
    attempt=$((attempt + 1))
    left=$(remaining_seconds "$deadline")
    if [ "$left" -le 0 ] || { [ "$attempt" -gt 1 ] && [ "$left" -lt "$MIN_PULL_ATTEMPT_SECONDS" ]; }; then
      echo "##[error]Unable to pull $SQL_IMAGE within ${PULL_BUDGET_SECONDS}s (${left}s remaining before attempt $attempt/$MAX_PULL_ATTEMPTS)"
      return 1
    fi

    echo "Pulling $SQL_IMAGE (attempt $attempt/$MAX_PULL_ATTEMPTS, ${left}s of ${PULL_BUDGET_SECONDS}s budget left)..."
    rc=0
    run_bounded "$left" docker pull "$SQL_IMAGE" || rc=$?
    if [ "$rc" -eq 0 ]; then
      left=$(remaining_seconds "$deadline")
      if [ "$left" -le 0 ]; then
        echo "##[error]docker pull $SQL_IMAGE finished past ${PULL_BUDGET_SECONDS}s budget"
        return 1
      fi
      pin_timeout=$(min_int "$left" "$DOCKER_OP_TIMEOUT_SECONDS")
      run_bounded "$pin_timeout" docker rm --force "$SQL_IMAGE_HOLD_CONTAINER" >/dev/null 2>&1 || true

      left=$(remaining_seconds "$deadline")
      if [ "$left" -le 0 ]; then
        echo "##[error]Unable to pin $SQL_IMAGE within ${PULL_BUDGET_SECONDS}s budget"
        return 1
      fi
      pin_timeout=$(min_int "$left" "$DOCKER_OP_TIMEOUT_SECONDS")
      rc=0
      run_bounded "$pin_timeout" docker create \
        --pull=never \
        --name "$SQL_IMAGE_HOLD_CONTAINER" \
        "$SQL_IMAGE" >/dev/null || rc=$?
      if [ "$rc" -eq 0 ]; then
        if [ "$(date +%s)" -ge "$deadline" ]; then
          bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
          echo "##[error]Pinning $SQL_IMAGE exceeded ${PULL_BUDGET_SECONDS}s budget"
          return 1
        fi
        echo "Pulled and pinned $SQL_IMAGE via $SQL_IMAGE_HOLD_CONTAINER in $(elapsed)s (attempt $attempt/$MAX_PULL_ATTEMPTS)."
        return 0
      fi
      if [ "$rc" -eq 124 ]; then
        bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
        echo "##[error]Pinning $SQL_IMAGE via docker create hit its ${pin_timeout}s timeout ($(elapsed)s elapsed of ${PULL_BUDGET_SECONDS}s pull budget)"
        left=$(remaining_seconds "$deadline")
        if [ "$left" -gt 0 ]; then
          rc=0
          run_bounded "$(min_int "$left" "$DOCKER_OP_TIMEOUT_SECONDS")" \
            docker version --format '{{.Server.Version}}' >/dev/null 2>&1 || rc=$?
          echo "Docker server version probe after pin timeout: exit $rc (0=responded, 124=timed out)."
        fi
        return 1
      fi
      echo "##[warning]Pinning $SQL_IMAGE via docker create failed with exit $rc (attempt $attempt/$MAX_PULL_ATTEMPTS, $(elapsed)s elapsed)"
    elif [ "$rc" -eq 124 ]; then
      echo "##[error]docker pull $SQL_IMAGE timed out after $(elapsed)s (budget ${PULL_BUDGET_SECONDS}s)"
      return 1
    else
      echo "##[warning]docker pull $SQL_IMAGE failed with exit $rc (attempt $attempt/$MAX_PULL_ATTEMPTS, $(elapsed)s elapsed)"
    fi

    if [ "$attempt" -ge "$MAX_PULL_ATTEMPTS" ]; then
      echo "##[error]Unable to pull $SQL_IMAGE after $MAX_PULL_ATTEMPTS attempts ($(elapsed)s elapsed)"
      return 1
    fi

    left=$(remaining_seconds "$deadline")
    if [ "$left" -lt $((PULL_RETRY_DELAY_SECONDS + MIN_PULL_ATTEMPT_SECONDS)) ]; then
      echo "##[error]Unable to pull $SQL_IMAGE: only ${left}s of ${PULL_BUDGET_SECONDS}s budget left after attempt $attempt"
      return 1
    fi
    if [ "$PULL_RETRY_DELAY_SECONDS" -gt 0 ]; then
      sleep "$PULL_RETRY_DELAY_SECONDS"
    fi
  done

  echo "##[error]Unable to pull $SQL_IMAGE within ${PULL_BUDGET_SECONDS}s"
  return 1
}

dump_diagnostics() {
  set +e
  echo "##[group]SQL Server container diagnostics ($SQL_CONTAINER)"
  run_bounded "$DIAGNOSTICS_TIMEOUT_SECONDS" docker ps -a
  run_bounded "$DIAGNOSTICS_TIMEOUT_SECONDS" docker inspect "$SQL_CONTAINER" --format \
    'status={{.State.Status}} exit={{.State.ExitCode}} oom={{.State.OOMKilled}} error={{.State.Error}}'
  run_bounded "$DIAGNOSTICS_TIMEOUT_SECONDS" docker logs --tail 200 "$SQL_CONTAINER"
  echo "##[endgroup]"
  set -e
}

# Probes container liveness and SQL readiness up to one absolute epoch deadline.
wait_until_ready() {
  local attempt_deadline=$1 attempt=$2 inspect_file=$3
  local probe=0 op_left op_timeout probe_left probe_timeout rem running sleep_for rc
  while [ "$(date +%s)" -lt "$attempt_deadline" ]; do
    op_left=$(remaining_seconds "$attempt_deadline")
    if [ "$op_left" -le 0 ]; then
      break
    fi
    op_timeout=$(min_int "$op_left" "$DOCKER_OP_TIMEOUT_SECONDS")
    : >"$inspect_file"
    rc=0
    run_bounded "$op_timeout" docker inspect -f '{{.State.Running}}' "$SQL_CONTAINER" \
      >"$inspect_file" 2>/dev/null || rc=$?
    if [ "$rc" -eq 124 ]; then
      echo "  docker inspect timed out for $SQL_CONTAINER during attempt $attempt"
      return 1
    fi
    running="$(tr -d '\r\n' <"$inspect_file")"
    if [ "$running" != "true" ]; then
      echo "  container $SQL_CONTAINER is no longer running (state=${running:-missing}) — abandoning attempt $attempt"
      return 1
    fi

    probe=$((probe + 1))
    probe_left=$(remaining_seconds "$attempt_deadline")
    if [ "$probe_left" -le 0 ]; then
      break
    fi
    probe_timeout=$(min_int "$probe_left" "$PROBE_EXEC_TIMEOUT_SECONDS")
    if run_bounded "$probe_timeout" docker exec "$SQL_CONTAINER" \
        /opt/mssql-tools18/bin/sqlcmd \
        -S localhost -U sa -P "$SQL_PASSWORD" \
        -C -b -l "$PROBE_LOGIN_TIMEOUT_SECONDS" -Q "SELECT 1" >/dev/null 2>&1; then
      if [ "$(date +%s)" -ge "$attempt_deadline" ]; then
        echo "  SQL Server ($SQL_CONTAINER) answered after deadline on attempt $attempt"
        return 1
      fi
      echo "SQL Server ($SQL_CONTAINER) is ready after $(elapsed)s (attempt $attempt, probe $probe)."
      return 0
    fi

    rem=$(remaining_seconds "$attempt_deadline")
    if [ "$rem" -le 0 ]; then
      break
    fi
    echo "  probe $probe failed, ${rem}s left for attempt $attempt..."
    if [ "$PROBE_INTERVAL_SECONDS" -gt 0 ]; then
      sleep_for=$(min_int "$rem" "$PROBE_INTERVAL_SECONDS")
      sleep "$sleep_for"
    fi
  done
  echo "  SQL Server ($SQL_CONTAINER) did not answer before attempt $attempt deadline ($(elapsed)s elapsed)"
  return 1
}

start_server() {
  if [ -z "${SQL_PASSWORD:-}" ]; then
    echo "##[error]SQL_PASSWORD must be set" >&2
    exit 2
  fi
  require_non_empty SQL_IMAGE "$SQL_IMAGE"
  validate_hold_container
  require_non_empty SQL_NETWORK "$SQL_NETWORK"
  require_non_empty SQL_HOSTNAME "$SQL_HOSTNAME"
  require_non_empty SQL_WORKSPACE "$SQL_WORKSPACE"
  require_positive_int SQL_HOST_PORT "$SQL_HOST_PORT"
  if [ "$SQL_HOST_PORT" -gt 65535 ]; then
    echo "##[error]SQL_HOST_PORT must be between 1 and 65535, got '$SQL_HOST_PORT'" >&2
    exit 2
  fi
  require_positive_int READY_TIMEOUT_SECONDS "$READY_TIMEOUT_SECONDS"
  require_positive_int MAX_START_ATTEMPTS "$MAX_START_ATTEMPTS"
  require_positive_int START_BUDGET_SECONDS "$START_BUDGET_SECONDS"
  require_positive_int PROBE_LOGIN_TIMEOUT_SECONDS "$PROBE_LOGIN_TIMEOUT_SECONDS"
  require_positive_int PROBE_EXEC_TIMEOUT_SECONDS "$PROBE_EXEC_TIMEOUT_SECONDS"
  require_non_negative_int PROBE_INTERVAL_SECONDS "$PROBE_INTERVAL_SECONDS"
  require_positive_int DOCKER_OP_TIMEOUT_SECONDS "$DOCKER_OP_TIMEOUT_SECONDS"
  require_positive_int DIAGNOSTICS_TIMEOUT_SECONDS "$DIAGNOSTICS_TIMEOUT_SECONDS"
  require_positive_int CLEANUP_TIMEOUT_SECONDS "$CLEANUP_TIMEOUT_SECONDS"

  local required_file
  for required_file in \
    "$SQL_WORKSPACE/conf/mssql.conf" \
    "$SQL_WORKSPACE/mssql.pem" \
    "$SQL_WORKSPACE/mssql.key"; do
    if [ ! -f "$required_file" ]; then
      echo "##[error]Required SQL Server file not found: $required_file"
      return 1
    fi
  done

  local start_deadline=$((START_TIME + START_BUDGET_SECONDS)) left rc op_timeout

  left=$(remaining_seconds "$start_deadline")
  if [ "$left" -le 0 ]; then
    bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
    echo "##[error]Start budget (${START_BUDGET_SECONDS}s) exhausted before image preflight"
    return 1
  fi
  op_timeout=$(min_int "$left" "$DOCKER_OP_TIMEOUT_SECONDS")
  rc=0
  run_bounded "$op_timeout" docker image inspect "$SQL_IMAGE" >/dev/null 2>&1 || rc=$?
  if [ "$rc" -eq 124 ]; then
    bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
    echo "##[error]docker image inspect $SQL_IMAGE timed out after $(elapsed)s"
    return 1
  elif [ "$rc" -ne 0 ]; then
    bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
    echo "##[error]SQL Server image $SQL_IMAGE is not present locally; run 'pull' first"
    return 1
  fi

  left=$(remaining_seconds "$start_deadline")
  if [ "$left" -le 0 ]; then
    bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
    echo "##[error]Start budget (${START_BUDGET_SECONDS}s) exhausted before network preflight"
    return 1
  fi
  op_timeout=$(min_int "$left" "$DOCKER_OP_TIMEOUT_SECONDS")
  rc=0
  run_bounded "$op_timeout" docker network inspect "$SQL_NETWORK" >/dev/null 2>&1 || rc=$?
  if [ "$rc" -eq 124 ]; then
    bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
    echo "##[error]docker network inspect $SQL_NETWORK timed out after $(elapsed)s"
    return 1
  elif [ "$rc" -ne 0 ]; then
    bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
    echo "##[error]Docker network $SQL_NETWORK does not exist; create it before starting SQL Server"
    return 1
  fi

  INSPECT_FILE="$(mktemp)"

  local attempt=0 attempt_start attempt_deadline
  while [ "$attempt" -lt "$MAX_START_ATTEMPTS" ]; do
    attempt=$((attempt + 1))
    attempt_start=$(date +%s)
    left=$((start_deadline - attempt_start))
    if [ "$left" -le 0 ]; then
      bounded_rm "$SQL_CONTAINER"
      bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
      echo "##[error]SQL Server ($SQL_CONTAINER) did not become ready within ${START_BUDGET_SECONDS}s"
      return 1
    fi

    attempt_deadline=$((attempt_start + READY_TIMEOUT_SECONDS))
    if [ "$attempt_deadline" -gt "$start_deadline" ]; then
      attempt_deadline=$start_deadline
    fi
    echo "Starting $SQL_CONTAINER (attempt $attempt/$MAX_START_ATTEMPTS, $((attempt_deadline - attempt_start))s attempt budget, ${left}s total budget left)..."

    op_timeout=$(min_int "$left" "$DOCKER_OP_TIMEOUT_SECONDS")
    run_bounded "$op_timeout" docker rm --force "$SQL_CONTAINER" >/dev/null 2>&1 || true

    left=$(remaining_seconds "$attempt_deadline")
    if [ "$left" -le 0 ]; then
      echo "##[warning]Removing stale $SQL_CONTAINER exhausted attempt $attempt deadline ($(elapsed)s elapsed)"
    else
      rc=0
      run_bounded "$left" docker run \
        --pull=never \
        -e "ACCEPT_EULA=Y" \
        -e "MSSQL_SA_PASSWORD=$SQL_PASSWORD" \
        -p "${SQL_HOST_PORT}:1433" \
        --hostname "$SQL_HOSTNAME" \
        --network "$SQL_NETWORK" \
        --name "$SQL_CONTAINER" \
        -v "$SQL_WORKSPACE/conf/mssql.conf:/var/opt/mssql/mssql.conf" \
        -v "$SQL_WORKSPACE/mssql.pem:/etc/ssl/certs/mssql.pem" \
        -v "$SQL_WORKSPACE/mssql.key:/etc/ssl/private/mssql.key" \
        -u 0:0 \
        -d "$SQL_IMAGE" >/dev/null || rc=$?
      if [ "$rc" -eq 0 ]; then
        if [ "$(date +%s)" -ge "$attempt_deadline" ]; then
          echo "##[warning]docker run for $SQL_CONTAINER finished past attempt $attempt deadline ($(elapsed)s elapsed)"
        else
          echo "Waiting for SQL Server ($SQL_CONTAINER) to accept connections..."
          if wait_until_ready "$attempt_deadline" "$attempt" "$INSPECT_FILE"; then
            # $SQL_CONTAINER is now running and pins $SQL_IMAGE; release the pull hold.
            bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
            return 0
          fi
        fi
      elif [ "$rc" -eq 124 ]; then
        echo "##[warning]docker run timed out for $SQL_CONTAINER (attempt $attempt/$MAX_START_ATTEMPTS, $(elapsed)s elapsed)"
      else
        echo "##[warning]docker run failed with exit $rc for $SQL_CONTAINER (attempt $attempt/$MAX_START_ATTEMPTS)"
      fi
    fi

    dump_diagnostics
    if [ "$attempt" -lt "$MAX_START_ATTEMPTS" ]; then
      echo "##[warning]SQL Server ($SQL_CONTAINER) failed startup (attempt $attempt/$MAX_START_ATTEMPTS)"
    fi
  done

  bounded_rm "$SQL_CONTAINER"
  bounded_rm "$SQL_IMAGE_HOLD_CONTAINER"
  echo "##[error]SQL Server ($SQL_CONTAINER) did not become ready after $MAX_START_ATTEMPTS attempts ($(elapsed)s elapsed)"
  return 1
}

case "$action" in
  pull) pull_image ;;
  start) start_server ;;
  *) usage ;;
esac
