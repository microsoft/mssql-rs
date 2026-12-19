#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# connect.sh — macOS side, step 2. Downloads the signed client certificate and
# profile from the signer job, assembles the .ovpn with the local key, starts
# OpenVPN as a daemon, and waits until the SQL host is reachable through the
# tunnel.
#
# Required env:
#   CERT_ARTIFACT_NAME  Published by sign-csr.sh.
#   VPN_KEY_DIR         Holds client.key from new-csr.sh; the .ovpn, pid file
#                       and log are written here too.
#   DB_HOST, DB_PORT    Set by sql-host/poll-for-endpoint.sh.
#   plus the artifact-lib.sh env.
#
# Optional env:
#   VPN_CLIENT_PREFIX   default 192.168.125. — the gateway's client pool.
#   CERT_WAIT_SECONDS   default 900; the signer starts long before the mac
#                       build ends, so this only covers a slow signer.
#   VPN_UP_SECONDS      default 120
#   TUNNELBLICK_URL     Mirror of the pinned fallback disk image.

set -euo pipefail

: "${CERT_ARTIFACT_NAME:?}" "${VPN_KEY_DIR:?}" "${DB_HOST:?}" "${DB_PORT:?}"

# shellcheck source=.pipeline/scripts/vpn/artifact-lib.sh
. "$(dirname "$0")/artifact-lib.sh"
# shellcheck source=.pipeline/scripts/vpn/process-lib.sh
. "${BASH_SOURCE[0]%/*}/process-lib.sh"

vpn_check_name "${CERT_ARTIFACT_NAME}"
VPN_CLIENT_PREFIX="${VPN_CLIENT_PREFIX:-192.168.125.}"
CERT_WAIT_SECONDS="${CERT_WAIT_SECONDS:-900}"
VPN_UP_SECONDS="${VPN_UP_SECONDS:-120}"
TUNNELBLICK_URL="${TUNNELBLICK_URL:-https://github.com/Tunnelblick/Tunnelblick/releases/download/v4.0.1/Tunnelblick_4.0.1_build_5971.dmg}"

key="${VPN_KEY_DIR}/client.key"
if [ ! -s "${key}" ]; then
    echo "ERROR: ${key} is missing; new-csr.sh must run earlier in this job." >&2
    exit 1
fi

echo "=== Waiting for signed certificate ${CERT_ARTIFACT_NAME} ==="
vpn_wait_and_download "${CERT_ARTIFACT_NAME}" "${VPN_KEY_DIR}/signed" "${CERT_WAIT_SECONDS}"
crt="$(find "${VPN_KEY_DIR}/signed" -type f -name client.crt | head -n 1)"
template="$(find "${VPN_KEY_DIR}/signed" -type f -name profile.ovpn.template | head -n 1)"
if [ -z "${crt}" ] || [ -z "${template}" ]; then
    echo "ERROR: ${CERT_ARTIFACT_NAME} must contain client.crt and profile.ovpn.template." >&2
    exit 1
fi
openssl x509 -in "${crt}" -noout -subject -issuer -enddate

if [ "$(openssl x509 -in "${crt}" -noout -pubkey | openssl pkey -pubin -outform DER | openssl dgst -sha256)" \
    != "$(openssl pkey -in "${key}" -pubout -outform DER | openssl dgst -sha256)" ]; then
    echo "ERROR: signed certificate does not match the local key." >&2
    exit 1
fi

ovpn="${VPN_KEY_DIR}/mssql-rs.ovpn"
(
    umask 077
    TEMPLATE="${template}" CRT="${crt}" KEY="${key}" python3 - > "${ovpn}" <<'PY'
import os, re

profile = open(os.environ["TEMPLATE"]).read()
cert = open(os.environ["CRT"]).read().strip()
key = open(os.environ["KEY"]).read().strip()

# Azure's generated vpnconfig.ovpn carries $CLIENTCERTIFICATE / $PRIVATEKEY
# placeholders inside <cert>/<key>; templates stored without them get the
# blocks appended.
if "$CLIENTCERTIFICATE" in profile and "$PRIVATEKEY" in profile:
    profile = profile.replace("$CLIENTCERTIFICATE", cert).replace("$PRIVATEKEY", key)
else:
    profile = re.sub(r"<cert>.*?</cert>\s*", "", profile, flags=re.S)
    profile = re.sub(r"<key>.*?</key>\s*", "", profile, flags=re.S)
    profile = profile.rstrip() + f"\n<cert>\n{cert}\n</cert>\n<key>\n{key}\n</key>\n"

# The daemon's --log decides where output goes; drop any profile log lines.
lines = [l for l in profile.splitlines() if not re.match(r"\s*(log|log-append)\s", l)]
print("\n".join(lines))
PY
)
grep -E '^(remote|proto|dev|port) ' "${ovpn}" || true

openvpn_bin=""
brew_pkg="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/ensure-macos-brew-pkg.sh"
if command -v brew >/dev/null 2>&1 && bash "${brew_pkg}" openvpn >/dev/null; then
    openvpn_bin="$(brew --prefix openvpn)/sbin/openvpn"
fi
if [ -z "${openvpn_bin}" ] || [ ! -x "${openvpn_bin}" ]; then
    echo "Homebrew openvpn unavailable; falling back to Tunnelblick's bundled binary."
    curl -sS -f -L --connect-timeout 10 --max-time 600 -o "${VPN_KEY_DIR}/Tunnelblick.dmg" "${TUNNELBLICK_URL}"
    # Published checksum: https://github.com/Tunnelblick/Tunnelblick/releases/tag/v4.0.1
    if ! (cd "${VPN_KEY_DIR}" &&
        printf '%s  Tunnelblick.dmg\n' 403b0e9bb110dd9ce3251d8921cb81751e195623e6b579847b1db6fbb2e44031 |
            shasum -a 256 -c -); then
        echo "##vso[task.logissue type=error]Tunnelblick disk image failed SHA-256 verification." >&2
        exit 1
    fi
    hdiutil attach "${VPN_KEY_DIR}/Tunnelblick.dmg" -mountpoint "${VPN_KEY_DIR}/tunnelblick" -nobrowse -quiet
    openvpn_bin="${VPN_KEY_DIR}/tunnelblick/Tunnelblick.app/Contents/Resources/openvpn/default"
fi
"${openvpn_bin}" --version | head -n 1

pidfile="${VPN_KEY_DIR}/openvpn.pid"
sudo "${openvpn_bin}" --config "${ovpn}" --daemon mssql-rs-vpn \
    --writepid "${pidfile}" --log "${VPN_KEY_DIR}/openvpn.log"
if ! vpn_record_identity "${VPN_KEY_DIR}"; then
    echo "##vso[task.logissue type=error]Could not identify the OpenVPN process started by this job." >&2
    exit 1
fi

echo "=== Waiting for a ${VPN_CLIENT_PREFIX}x address ==="
deadline=$(( $(date +%s) + VPN_UP_SECONDS ))
while ! ifconfig | grep -q "inet ${VPN_CLIENT_PREFIX//./\\.}"; do
    if [ "$(date +%s)" -ge "${deadline}" ]; then
        echo "##vso[task.logissue type=error]VPN did not come up within ${VPN_UP_SECONDS}s."
        sudo tail -n 80 "${VPN_KEY_DIR}/openvpn.log" || true
        exit 1
    fi
    sleep 3
done
ifconfig | grep "inet ${VPN_CLIENT_PREFIX//./\\.}"

echo "=== Checking ${DB_HOST}:${DB_PORT} through the tunnel ==="
for attempt in $(seq 1 20); do
    if nc -z -w 5 "${DB_HOST}" "${DB_PORT}"; then
        break
    fi
    if [ "${attempt}" -eq 20 ]; then
        echo "##vso[task.logissue type=error]${DB_HOST}:${DB_PORT} unreachable through the VPN."
        netstat -rn -f inet || true
        sudo tail -n 80 "${VPN_KEY_DIR}/openvpn.log" || true
        exit 1
    fi
    sleep 3
done

# PRELOGIN smoke test ([MS-TDS] 2.2.6.5): proves a TDS server answers, not just
# that something accepts TCP on the port.
DB_HOST="${DB_HOST}" DB_PORT="${DB_PORT}" python3 - <<'PY'
import os, socket, struct, time

payload = bytes([
    0x00, 0x00, 0x0B, 0x00, 0x06,   # VERSION at 11, length 6
    0x01, 0x00, 0x11, 0x00, 0x01,   # ENCRYPTION at 17, length 1
    0xFF,                           # terminator
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00,                           # ENCRYPT_OFF
])
packet = struct.pack(">BBHHBB", 0x12, 0x01, 8 + len(payload), 0, 1, 0) + payload
# recv may return a partial header; read until 8 bytes, EOF or the deadline.
deadline = time.monotonic() + 15
header = b""
with socket.create_connection((os.environ["DB_HOST"], int(os.environ["DB_PORT"])), timeout=15) as s:
    s.sendall(packet)
    while len(header) < 8:
        left = deadline - time.monotonic()
        if left <= 0:
            break
        s.settimeout(left)
        try:
            chunk = s.recv(8 - len(header))
        except socket.timeout:
            break
        if not chunk:
            break
        header += chunk
if len(header) < 8 or header[0] != 0x04:
    raise SystemExit(f"unexpected PRELOGIN response header: {header.hex()}")
print(f"PRELOGIN response received ({struct.unpack('>H', header[2:4])[0]} bytes).")
PY
echo "VPN up; SQL host ${DB_HOST}:${DB_PORT} answers PRELOGIN."
