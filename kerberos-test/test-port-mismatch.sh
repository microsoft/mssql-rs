#!/bin/bash
# Verify the port-only fixture after acquiring a TGT in the client container.
# Usage: bash ./test-port-mismatch.sh [client-container]
set -euo pipefail

CLIENT_CONTAINER="${1:-kerberos-client}"

docker exec "$CLIENT_CONTAINER" kvno MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL

for principal in \
    MSSQLSvc/sql.example.local@EXAMPLE.LOCAL \
    MSSQLSvc/sql.example.local:14333@EXAMPLE.LOCAL; do
    if output="$(docker exec -e LC_ALL=C "$CLIENT_CONTAINER" kvno "$principal" 2>&1)"; then
        echo "ERROR: Unregistered principal unexpectedly resolved: $principal"
        exit 1
    fi
    if ! grep -Eq 'Server( [^[:space:]]+)? not found in Kerberos database' <<< "$output"; then
        echo "ERROR: Expected an unknown principal for $principal, got: $output"
        exit 1
    fi
done

echo "Verified: the registered TCP port resolves; missing and mismatched ports do not."
