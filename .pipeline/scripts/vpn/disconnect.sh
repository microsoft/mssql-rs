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

pidfile="${VPN_KEY_DIR}/openvpn.pid"
if [ -f "${pidfile}" ]; then
    pid="$(cat "${pidfile}")"
    if [[ "${pid}" =~ ^[0-9]+$ ]]; then
        sudo kill "${pid}" 2>/dev/null || true
        for _ in $(seq 1 10); do
            sudo kill -0 "${pid}" 2>/dev/null || break
            sleep 1
        done
        sudo kill -9 "${pid}" 2>/dev/null || true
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
echo "VPN torn down; key material removed."
exit 0
