#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# Probes the SQL container for features that reduced servers such as
# mcr.microsoft.com/mssql/azure-sql-db-server lack, and publishes the missing
# ones as DB_CAPABILITIES (comma separated; empty on a full SQL Server). Tests
# skip only on a name in that list. The names are validated by
# check-capability-skips.py, tests/common, conftest.py and odbc_test_fixture.h.
#
# Usage: probe-sql-capabilities.sh   (SQL_PASSWORD required)
set -uo pipefail

SQL_CONTAINER=${SQL_CONTAINER:-sqlserver}
: "${SQL_PASSWORD:?SQL_PASSWORD must be set}"
probe_db="capprobe_$$"

# A failing query means the capability is missing; a probe that cannot reach
# the server at all is an error, so the connection is checked first.
sql() {
  docker exec -e SQLCMDPASSWORD="$SQL_PASSWORD" "$SQL_CONTAINER" \
    /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -C -b -l 30 "$@" >/dev/null 2>&1
}

if ! sql -Q "SELECT 1"; then
  echo "##[error]capability probe cannot connect to $SQL_CONTAINER" >&2
  exit 1
fi

missing=()

if ! sql -Q "CREATE DATABASE [$probe_db]"; then
  echo "##[error]capability probe cannot create a scratch database" >&2
  exit 1
fi

sql -Q "USE [$probe_db]" || missing+=(use_database)
sql -Q "SELECT TOP 1 name FROM [$probe_db].sys.objects" || missing+=(cross_database_reference)
sql -Q "ALTER DATABASE [$probe_db] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; ALTER DATABASE [$probe_db] SET MULTI_USER" \
  || missing+=(alter_database)
sql -Q "EXEC('CREATE SCHEMA capprobe_schema'); DROP SCHEMA capprobe_schema" || missing+=(create_schema)
{ sql -d tempdb -Q "SELECT 1" && sql -d msdb -Q "SELECT 1"; } || missing+=(login_system_db)
sql -Q "IF (SELECT COUNT(*) FROM sys.databases WHERE name IN (N'tempdb', N'model', N'msdb')) <> 3 RAISERROR('not listed', 16, 1)" \
  || missing+=(system_dbs_listed)

# The two below are observed behaviours of azure-sql-db-server, not features
# with a failing statement: it reports the base type name for alias-typed
# columns, and declares a JSON value's length instead of streaming it (PLP
# unknown length). Both are detected from the server edition.
edition=$(docker exec -e SQLCMDPASSWORD="$SQL_PASSWORD" "$SQL_CONTAINER" \
  /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -C -h -1 -W -Q "SET NOCOUNT ON; SELECT CAST(SERVERPROPERTY('EngineEdition') AS int)" 2>/dev/null | tr -d '[:space:]')
if [ "$edition" = "5" ]; then
  missing+=(alias_type_names utf8_binary_fetch)
fi

sql -Q "DROP DATABASE [$probe_db]" || echo "##[warning]could not drop $probe_db"

caps=$(IFS=,; echo "${missing[*]:-}")
echo "DB_CAPABILITIES (missing): ${caps:-<none>}"
echo "##vso[task.setvariable variable=DB_CAPABILITIES]$caps"
