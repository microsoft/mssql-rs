#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# watch-consumer.sh — keep the VPN signer job alive until its macOS consumer
# finishes, and fail when the consumer fails. "Retry failed jobs" reruns only
# failed jobs, and the rerun macOS job publishes a new CSR for the next stage
# attempt; failing here makes Azure Pipelines rerun the signer with it, the
# same way sql-host/wait-for-teardown.sh does for the SQL host.
#
# Required env:
#   EXPECTED_CONSUMERS    JSON array of one {job, sentinel} object, as in
#                         sql-host/wait-for-teardown.sh.
#   SYSTEM_STAGENAME, SYSTEM_STAGEATTEMPT, BUILD_BUILDID, SYSTEM_COLLECTIONURI,
#   SYSTEM_TEAMPROJECT, SYSTEM_ACCESSTOKEN
#
# Optional env:
#   SENTINEL_SUFFIX       Appended to the sentinel name.
#   POLL_INTERVAL_SECONDS Default 15.
#   MAX_LIFETIME_MINUTES  Default 180. Fails on expiry.
#
# Exit codes: 0 consumer succeeded, 1 consumer failed or lifetime expired,
# 2 misconfiguration.

set -euo pipefail

: "${BUILD_BUILDID:?BUILD_BUILDID is required}"
: "${SYSTEM_COLLECTIONURI:?SYSTEM_COLLECTIONURI is required}"
: "${SYSTEM_TEAMPROJECT:?SYSTEM_TEAMPROJECT is required}"
: "${SYSTEM_ACCESSTOKEN:?SYSTEM_ACCESSTOKEN is required (expose via env: in YAML step)}"
: "${SYSTEM_STAGENAME:?SYSTEM_STAGENAME is required}"
: "${SYSTEM_STAGEATTEMPT:?SYSTEM_STAGEATTEMPT is required}"
: "${EXPECTED_CONSUMERS:?EXPECTED_CONSUMERS is required}"

POLL_INTERVAL_SECONDS="${POLL_INTERVAL_SECONDS:-15}"
MAX_LIFETIME_SECONDS=$(( ${MAX_LIFETIME_MINUTES:-180} * 60 ))
SENTINEL_SUFFIX="${SENTINEL_SUFFIX:-}"

collection="${SYSTEM_COLLECTIONURI%/}/"
project_enc="$(printf '%s' "${SYSTEM_TEAMPROJECT}" | sed 's/ /%20/g')"
base="${collection}${project_enc}/_apis/build/builds/${BUILD_BUILDID}"
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
classifier="${script_dir}/../sql-host/consumer-state.py"

# Seconds left before the deadline, at least 1, so no request or sleep
# outlives MAX_LIFETIME.
left() {
    local n=$(( deadline - $(date +%s) ))
    [ "${n}" -gt 0 ] || n=1
    echo "${n}"
}

clip() {
    local l
    l="$(left)"
    [ "$1" -lt "${l}" ] && echo "$1" || echo "${l}"
}

fetch() {
    curl -sS -f --connect-timeout "$(clip 10)" --max-time "$(clip 60)" -H "Authorization: Bearer ${SYSTEM_ACCESSTOKEN}" \
        -H "Accept: application/json" "$1"
}

echo "Watching ${EXPECTED_CONSUMERS} (stage ${SYSTEM_STAGENAME}, attempt ${SYSTEM_STAGEATTEMPT})."
deadline=$(( $(date +%s) + MAX_LIFETIME_SECONDS ))

while :; do
    if [ "$(date +%s)" -ge "${deadline}" ]; then
        echo "ERROR: max lifetime (${MAX_LIFETIME_SECONDS}s) reached before the consumer finished." >&2
        exit 1
    fi
    if ! artifacts="$(fetch "${base}/artifacts?api-version=7.1")" \
            || ! timeline="$(fetch "${base}/timeline?api-version=7.1")"; then
        echo "WARN: build API request failed; retrying." >&2
        sleep "$(clip "${POLL_INTERVAL_SECONDS}")"
        continue
    fi
    report="$(printf '{"timeline":%s,"artifacts":%s}' "${timeline}" "${artifacts}" \
        | EXPECTED_CONSUMERS="${EXPECTED_CONSUMERS}" \
          SYSTEM_STAGENAME="${SYSTEM_STAGENAME}" \
          SYSTEM_STAGEATTEMPT="${SYSTEM_STAGEATTEMPT}" \
          SENTINEL_SUFFIX="${SENTINEL_SUFFIX}" \
          python3 "${classifier}")"
    complete=false
    failed=()
    while IFS=$'\t' read -r kind value; do
        case "${kind}" in
            active|waiting) ;;
            failed) failed+=( "${value}" ) ;;
            complete) complete="${value}" ;;
            *) echo "ERROR: invalid consumer-state output." >&2; exit 2 ;;
        esac
    done <<< "${report}"

    if [ "${complete}" = true ]; then
        if [ "${#failed[@]}" -gt 0 ]; then
            printf 'ERROR: consumer failed: %s. Failing so a retry reruns the signer.\n' \
                "$(IFS='; '; echo "${failed[*]}")" >&2
            exit 1
        fi
        echo "Consumer succeeded."
        exit 0
    fi
    sleep "$(clip "${POLL_INTERVAL_SECONDS}")"
done
