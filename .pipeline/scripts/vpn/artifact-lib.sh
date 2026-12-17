#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# Sourced helpers for the P2S VPN rendezvous between a macOS test job and its
# signer job. Same artifact REST pattern as sql-host/poll-for-endpoint.sh: the
# jobs run concurrently with no dependsOn, so they exchange pipeline artifacts.
#
# Required env: BUILD_BUILDID, SYSTEM_COLLECTIONURI, SYSTEM_TEAMPROJECT,
# SYSTEM_ACCESSTOKEN, AGENT_TEMPDIRECTORY.

: "${BUILD_BUILDID:?BUILD_BUILDID is required}"
: "${SYSTEM_COLLECTIONURI:?SYSTEM_COLLECTIONURI is required}"
: "${SYSTEM_TEAMPROJECT:?SYSTEM_TEAMPROJECT is required}"
: "${SYSTEM_ACCESSTOKEN:?SYSTEM_ACCESSTOKEN is required (expose via env: in YAML step)}"
: "${AGENT_TEMPDIRECTORY:?AGENT_TEMPDIRECTORY is required}"

VPN_POLL_INTERVAL_SECONDS="${VPN_POLL_INTERVAL_SECONDS:-10}"

_vpn_artifacts_url() {
    local collection="${SYSTEM_COLLECTIONURI%/}/"
    local project_enc
    project_enc="$(printf '%s' "${SYSTEM_TEAMPROJECT}" | sed 's/ /%20/g')"
    printf '%s' "${collection}${project_enc}/_apis/build/builds/${BUILD_BUILDID}/artifacts?api-version=7.1"
}

# Prints the download URL of artifact $1, or nothing if it is not published yet.
vpn_artifact_url() {
    local body
    body="$(curl -sS -f -H "Authorization: Bearer ${SYSTEM_ACCESSTOKEN}" \
        -H "Accept: application/json" "$(_vpn_artifacts_url)")" || return 1
    printf '%s' "${body}" | ARTIFACT="$1" python3 -c '
import json, os, sys
target = os.environ["ARTIFACT"]
for a in json.load(sys.stdin).get("value", []):
    if a.get("name") == target:
        print(a.get("resource", {}).get("downloadUrl", ""))
        break
'
}

# vpn_wait_and_download <artifact> <dest_dir> <max_wait_seconds> [abort_artifact]
# Blocks until the artifact exists, then extracts it into dest_dir. Returns 2
# without downloading if abort_artifact appears first, so a waiter can stop
# early when its peer job has already finished without producing anything.
vpn_wait_and_download() {
    local name="$1" dest="$2" max_wait="$3" abort_name="${4:-}"
    local deadline download_url="" attempt now
    deadline=$(( $(date +%s) + max_wait ))
    while :; do
        now="$(date +%s)"
        if [ "${now}" -ge "${deadline}" ]; then
            echo "##vso[task.logissue type=error]artifact ${name} did not appear within ${max_wait}s."
            return 1
        fi
        if download_url="$(vpn_artifact_url "${name}" 2>/dev/null)" && [ -n "${download_url}" ]; then
            break
        fi
        if [ -n "${abort_name}" ] && [ -n "$(vpn_artifact_url "${abort_name}" 2>/dev/null || true)" ]; then
            echo "${abort_name} was published before ${name}; giving up."
            return 2
        fi
        echo "$(date -u +%H:%M:%S) waiting for ${name}; $(( deadline - now ))s left."
        sleep "${VPN_POLL_INTERVAL_SECONDS}"
    done
    rm -rf "${dest}"
    mkdir -p "${dest}"
    for attempt in 1 2 3 4 5; do
        if curl -sS -f -L -H "Authorization: Bearer ${SYSTEM_ACCESSTOKEN}" \
                -o "${dest}/artifact.zip" "${download_url}"; then
            python3 -m zipfile -e "${dest}/artifact.zip" "${dest}"
            rm -f "${dest}/artifact.zip"
            return 0
        fi
        echo "WARN: ${name} download attempt ${attempt} failed; retrying." >&2
        sleep $(( attempt * 5 ))
    done
    echo "ERROR: failed to download ${name} after 5 attempts." >&2
    return 1
}

# Names are embedded in ##vso commands and certificate subjects, so keep them
# to a safe character set.
vpn_check_name() {
    if [[ ! "$1" =~ ^[A-Za-z0-9_.-]+$ ]]; then
        echo "ERROR: invalid artifact or CN name '$1'." >&2
        return 1
    fi
}
