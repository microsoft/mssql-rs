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

wait_for_openvpn_exit() {
    local pid="$1" seconds="$2" attempt state result
    for ((attempt=0; attempt<=seconds; attempt++)); do
        # A failed privileged signal is not proof the process has exited.
        result=0
        state="$(python3 -c '
import subprocess
import sys

try:
    sys.exit(subprocess.run(["ps", "-p", sys.argv[1], "-o", "stat="], timeout=2).returncode)
except subprocess.TimeoutExpired:
    sys.exit("ps timed out")
' "${pid}" 2>&1)" || result=$?
        if [ "${result}" -eq 1 ] && [ -z "${state}" ]; then
            return 0
        elif [ "${result}" -ne 0 ] || ! [[ "${state}" =~ ^[[:space:]]*[DIRSTUZ][^[:space:]]*[[:space:]]*$ ]]; then
            echo "##vso[task.logissue type=error]Could not check the OpenVPN process (ps exit ${result}): ${state}" >&2
            return 2
        elif [[ "${state}" =~ ^[[:space:]]*Z ]]; then
            return 0
        fi
        if [ "${attempt}" -lt "${seconds}" ]; then
            sleep 1
        fi
    done
    return 1
}

stop_openvpn() {
    local pid="$1" seconds=0 signal
    for signal in TERM KILL; do
        wait_for_openvpn_exit "${pid}" "${seconds}" && return 0
        [ "$?" -eq 1 ] || return 2
        sudo -n kill "-${signal}" "${pid}" 2>/dev/null || true
        seconds=10
    done
    wait_for_openvpn_exit "${pid}" 5 && return 0
    [ "$?" -eq 1 ] || return 2
    echo "##vso[task.logissue type=error]OpenVPN is still running after SIGKILL." >&2
    return 1
}

status=0
pidfile="${VPN_KEY_DIR}/openvpn.pid"
if [ -f "${pidfile}" ]; then
    if pid="$(sudo cat "${pidfile}")" && [[ "${pid}" =~ ^[1-9][0-9]*$ ]]; then
        stop_openvpn "${pid}" || status=1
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
