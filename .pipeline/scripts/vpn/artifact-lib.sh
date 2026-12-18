#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# Sourced helpers for the P2S VPN rendezvous between a macOS test job and its
# signer job. Same artifact REST pattern as sql-host/poll-for-endpoint.sh: the
# jobs run concurrently with no dependsOn, so they exchange pipeline artifacts.
#
# The artifact helpers need BUILD_BUILDID, SYSTEM_COLLECTIONURI,
# SYSTEM_TEAMPROJECT and SYSTEM_ACCESSTOKEN. They check for them when called
# rather than on source, so a step that only uses vpn_check_name (the signing
# step, which holds the CA key) does not need the build token.

VPN_POLL_INTERVAL_SECONDS="${VPN_POLL_INTERVAL_SECONDS:-10}"
VPN_REQUEST_TIMEOUT_SECONDS="${VPN_REQUEST_TIMEOUT_SECONDS:-60}"

# Seconds a request or sleep may take: the per-request cap, clipped to what is
# left before deadline $1, so a stalled request cannot outlive the deadline.
_vpn_budget() {
    local left=$(( $1 - $(date +%s) ))
    if [ "${left}" -gt "${VPN_REQUEST_TIMEOUT_SECONDS}" ]; then
        left="${VPN_REQUEST_TIMEOUT_SECONDS}"
    fi
    printf '%s' "${left}"
}

_vpn_require_ado_env() {
    local var
    for var in BUILD_BUILDID SYSTEM_COLLECTIONURI SYSTEM_TEAMPROJECT SYSTEM_ACCESSTOKEN; do
        if [ -z "${!var:-}" ]; then
            echo "ERROR: ${var} is required (expose via env: in the YAML step)." >&2
            return 1
        fi
    done
}

_vpn_build_url() {
    local collection="${SYSTEM_COLLECTIONURI%/}/"
    local project_enc
    project_enc="$(printf '%s' "${SYSTEM_TEAMPROJECT}" | sed 's/ /%20/g')"
    printf '%s' "${collection}${project_enc}/_apis/build/builds/${BUILD_BUILDID}"
}

# vpn_artifact_url <artifact> [max_seconds]
# Prints the download URL of the artifact, or nothing if it is not published yet.
vpn_artifact_url() {
    local body max_time="${2:-${VPN_REQUEST_TIMEOUT_SECONDS}}"
    _vpn_require_ado_env || return 1
    body="$(curl -sS -f --connect-timeout 10 --max-time "${max_time}" \
        -H "Authorization: Bearer ${SYSTEM_ACCESSTOKEN}" \
        -H "Accept: application/json" "$(_vpn_build_url)/artifacts?api-version=7.1")" || return 1
    printf '%s' "${body}" | ARTIFACT="$1" python3 -c '
import json, os, sys
target = os.environ["ARTIFACT"]
for a in json.load(sys.stdin).get("value", []):
    if a.get("name") == target:
        print(a.get("resource", {}).get("downloadUrl", ""))
        break
'
}

# vpn_wait_and_download <artifact> <dest_dir> <max_wait_seconds> [abort_artifact] [completion_check]
# Blocks until the artifact exists, then extracts it into dest_dir. Returns 2
# without downloading if abort_artifact appears first, so a waiter can stop
# early when its peer job has already finished without producing anything.
# Returns 3 if completion_check <remaining request budget> confirms no producer is running.
# Every request, retry and sleep is bounded by the same deadline. Callers may
# run this with errexit off (`|| rc=$?`), so each step checks its own status.
vpn_wait_and_download() {
    local name="$1" dest="$2" max_wait="$3" abort_name="${4:-}" completion_check="${5:-}"
    local deadline download_url="" attempt budget
    # Checked here, outside the polling loop's stderr-silenced calls, so a
    # missing variable fails at once instead of polling until the deadline.
    _vpn_require_ado_env || return 1
    deadline=$(( $(date +%s) + max_wait ))
    while :; do
        budget="$(_vpn_budget "${deadline}")"
        if [ "${budget}" -le 0 ]; then
            echo "##vso[task.logissue type=error]artifact ${name} did not appear within ${max_wait}s."
            return 1
        fi
        if download_url="$(vpn_artifact_url "${name}" "${budget}" 2>/dev/null)" && [ -n "${download_url}" ]; then
            break
        fi
        budget="$(_vpn_budget "${deadline}")"
        if [ -n "${abort_name}" ] && [ "${budget}" -gt 0 ] \
                && [ -n "$(vpn_artifact_url "${abort_name}" "${budget}" 2>/dev/null || true)" ]; then
            echo "${abort_name} was published before ${name}; giving up."
            return 2
        fi
        budget="$(_vpn_budget "${deadline}")"
        if [ -n "${completion_check}" ] && [ "${budget}" -gt 0 ] && "${completion_check}" "${budget}"; then
            return 3
        fi
        echo "$(date -u +%H:%M:%S) waiting for ${name}; $(( deadline - $(date +%s) ))s left."
        budget="$(_vpn_budget "${deadline}")"
        if [ "${budget}" -gt 0 ]; then
            sleep "$(( budget < VPN_POLL_INTERVAL_SECONDS ? budget : VPN_POLL_INTERVAL_SECONDS ))"
        fi
    done
    rm -rf "${dest}" && mkdir -p "${dest}" || return 1
    for attempt in 1 2 3 4 5; do
        budget="$(_vpn_budget "${deadline}")"
        if [ "${budget}" -le 0 ]; then
            break
        fi
        if curl -sS -f -L --connect-timeout 10 --max-time "${budget}" \
                -H "Authorization: Bearer ${SYSTEM_ACCESSTOKEN}" \
                -o "${dest}/artifact.zip" "${download_url}"; then
            if ! python3 -m zipfile -e "${dest}/artifact.zip" "${dest}"; then
                echo "ERROR: ${name} could not be extracted." >&2
                rm -rf "${dest}"
                return 1
            fi
            rm -f "${dest}/artifact.zip"
            return 0
        fi
        echo "WARN: ${name} download attempt ${attempt} failed; retrying." >&2
        budget="$(_vpn_budget "${deadline}")"
        if [ "${budget}" -gt 0 ]; then
            sleep "$(( budget < attempt * 5 ? budget : attempt * 5 ))"
        fi
    done
    echo "ERROR: failed to download ${name} before its ${max_wait}s deadline." >&2
    rm -rf "${dest}"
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
