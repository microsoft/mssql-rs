#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
set +x
set -euo pipefail

container="azure-sql-arm-smoke-${SYSTEM_JOBID:?}-${SYSTEM_JOBATTEMPT:?}"
image=mcr.microsoft.com/mssql/azure-sql-db-server:latest

bounded() { timeout --kill-after=2s "$@"; }
fail() { printf '##[error]%s\n' "$*" >&2; exit 1; }

redact() {
  local line
  while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ -n ${SQL_PASSWORD:-} ]]; then
      line=${line//"$SQL_PASSWORD"/[REDACTED]}
    fi
    printf '%s\n' "$line"
  done
}

sqlcmd() {
  local limit=$1 database=$2 query=$3
  bounded "$limit" docker exec --env SQLCMDPASSWORD "$container" \
    /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -d "$database" -C -b -l 5 -t 5 -Q "$query"
}

run() {
  local host image_info platform image_id digest output='' started left elapsed
  host=$(bounded 10s uname -m)
  printf 'Host architecture: %s\n' "$host"
  [[ $host == aarch64 || $host == arm64 ]] || fail 'The smoke job needs a native ARM64 host.'
  [[ -n ${SQL_PASSWORD:-} && ${SQL_PASSWORD_GENERATED:-} == 1 ]] || fail 'No job-local SA password was generated.'

  bounded 1800s docker pull --platform linux/arm64 "$image" || fail 'ARM64 image pull failed.'
  image_info=$(bounded 15s docker image inspect \
    --format '{{.Os}}/{{.Architecture}} {{.Id}} {{join .RepoDigests ","}}' "$image")
  read -r platform image_id digest <<< "$image_info"
  printf 'Pulled image: %s; ID: %s; digest: %s\n' "$platform" "$image_id" "$digest"
  [[ $platform == linux/arm64 ]] || fail 'The pulled image is not linux/arm64.'

  # See the Azure SQL Database container quickstart for license and resource settings.
  export MSSQL_SA_PASSWORD="$SQL_PASSWORD" SQLCMDPASSWORD="$SQL_PASSWORD"
  started=$SECONDS
  bounded 30s docker run --detach --pull=never --platform linux/arm64 --name "$container" \
    --cpus 2 --memory 2g --env ACCEPT_EULA=Y --env MSSQL_SA_PASSWORD "$image_id" 2>&1 | redact \
    || fail 'Azure SQL Database container launch failed.'
  unset MSSQL_SA_PASSWORD
  echo 'Container launched; waiting for a SQL response.'

  while (( (left = 180 - (SECONDS - started)) > 0 )); do
    if output=$(sqlcmd "$((left < 12 ? left : 12))s" master 'SELECT @@VERSION AS version;' 2>&1); then
      elapsed=$((SECONDS - started))
      if (( elapsed < 180 )); then
        printf 'First successful SQL query after %ss (from docker run, excluding pull).\n' "$elapsed"
        printf '%s\n' "$output" | redact

        # Check engine identity in a user database, as in the quickstart.
        sqlcmd 12s master 'CREATE DATABASE arm_smoke;' 2>&1 | redact \
          || fail 'SQL responded, but creating the smoke database failed.'
        sqlcmd 12s arm_smoke "SET NOCOUNT ON;
          SELECT SERVERPROPERTY('Edition') AS edition, SERVERPROPERTY('EngineEdition') AS engine_edition;
          IF COALESCE(CONVERT(int, SERVERPROPERTY('EngineEdition')), 0) <> 5
            OR COALESCE(CONVERT(nvarchar(128), SERVERPROPERTY('Edition')), '') <> N'SQL Azure'
            THROW 50000, 'Expected SQL Azure (EngineEdition 5).', 1;" 2>&1 | redact \
          || fail 'SQL responded, but the Azure SQL edition query or check failed.'
        echo 'Azure SQL Database edition confirmed.'
        return
      fi
    fi
    left=$((180 - (SECONDS - started)))
    (( left > 0 )) || break
    sleep "$((left < 2 ? left : 2))"
  done
  printf '%s\n' "$output" | redact
  fail 'No successful SQL query within the 180-second launch/readiness budget.'
}

cleanup() {
  local match status=0
  echo 'Host architecture:'
  bounded 10s uname -m || status=1
  match=$(bounded 15s docker container ls --all --filter "name=^/${container}$" --format '{{.Names}}') \
    || fail 'Could not list containers for smoke diagnostics and cleanup.'
  if [[ -z "$match" ]]; then
    echo 'No smoke container exists; no container logs or cleanup available.'
    return "$status"
  fi
  echo 'Azure SQL Database container logs:'
  bounded 15s docker logs "$container" 2>&1 | redact || status=1
  bounded 15s docker rm --force --volumes "$container" || status=1
  return "$status"
}

case "${1:-}" in
  run) run ;;
  cleanup) cleanup ;;
  *) fail "usage: $0 run|cleanup" ;;
esac
