#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# disconnect.sh — macOS side, teardown. Stops OpenVPN and deletes the client
# key, certificate and assembled profile. Runs under always(), so it must not
# fail when earlier steps never started the tunnel.
#
# Required env: VPN_KEY_DIR

set -uo pipefail

: "${VPN_KEY_DIR:?VPN_KEY_DIR is required}"

# shellcheck source=.pipeline/scripts/vpn/process-lib.sh
. "${BASH_SOURCE[0]%/*}/process-lib.sh" || exit 1

wait_for_openvpn_exit() {
    local pid="$1" seconds="$2" expected="$3" attempt current result
    for ((attempt=0; attempt<=seconds; attempt++)); do
        result=0
        current="$(vpn_process_identity "${pid}")" || result=$?
        if [ "${result}" -eq 1 ]; then
            return 0
        elif [ "${result}" -ne 0 ]; then
            echo "##vso[task.logissue type=error]Could not check the OpenVPN process." >&2
            return 2
        elif [ "${current}" != "${expected}" ]; then
            echo "##vso[task.logissue type=error]PID no longer matches the recorded OpenVPN process; will not signal it." >&2
            return 2
        fi
        if [ "${attempt}" -lt "${seconds}" ]; then
            sleep 1
        fi
    done
    return 1
}

stop_openvpn() {
    local pid="$1" expected="$2" seconds=0 signal result=0
    if [ -z "${expected}" ]; then
        expected="$(vpn_process_identity "${pid}")" || result=$?
        case "${result}" in
            1) return 0 ;;
            0) ;;
            *)
                echo "##vso[task.logissue type=error]Could not check the OpenVPN process." >&2
                return 2
                ;;
        esac
        if ! [[ "${expected}" == "${pid} 0 "* ]] ||
            ! vpn_is_job_openvpn "${VPN_KEY_DIR}" "${expected}"; then
            echo "##vso[task.logissue type=error]Cannot verify OpenVPN belongs to this job; will not signal it." >&2
            return 2
        fi
    fi
    for signal in TERM KILL; do
        wait_for_openvpn_exit "${pid}" "${seconds}" "${expected}" && return 0
        [ "$?" -eq 1 ] || return 2
        sudo -n kill "-${signal}" "${pid}" 2>/dev/null || true
        seconds=10
    done
    wait_for_openvpn_exit "${pid}" 5 "${expected}" && return 0
    [ "$?" -eq 1 ] || return 2
    echo "##vso[task.logissue type=error]OpenVPN is still running after SIGKILL." >&2
    return 1
}

status=0
pidfile="${VPN_KEY_DIR}/openvpn.pid"
if [ -f "${pidfile}" ]; then
    if pid="$(vpn_read_pid "${pidfile}")"; then
        expected=""
        if [ -f "${VPN_KEY_DIR}/openvpn.identity" ]; then
            IFS= read -r expected < "${VPN_KEY_DIR}/openvpn.identity" || expected=""
        fi
        stop_openvpn "${pid}" "${expected}" || status=1
    else
        echo "##vso[task.logissue type=error]Could not read a valid OpenVPN PID; OpenVPN may still be running." >&2
        status=1
    fi
fi

if [ -f "${VPN_KEY_DIR}/openvpn.log" ]; then
    echo "=== openvpn.log (tail) ==="
    sudo tail -n 40 "${VPN_KEY_DIR}/openvpn.log" || true
fi

if [ -d "${VPN_KEY_DIR}/tunnelblick" ]; then
    hdiutil detach "${VPN_KEY_DIR}/tunnelblick" -quiet || true
fi

if [ -d "${VPN_KEY_DIR}" ]; then
    sudo find "${VPN_KEY_DIR}" -type f \( -name '*.key' -o -name '*.crt' -o -name '*.ovpn' -o -name '*.template' \) \
        -exec rm -P {} \; 2>/dev/null || true
    if ! sudo rm -rf "${VPN_KEY_DIR}"; then
        echo "##vso[task.logissue type=error]Could not remove the VPN client directory." >&2
        exit 1
    fi
fi
[ "${status}" -eq 0 ] || exit "${status}"
echo "VPN torn down; key material removed."
exit 0
