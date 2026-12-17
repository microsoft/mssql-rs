#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# rotate-root.sh — rotates the P2S VPN root used by the macOS CI jobs. Runs in
# AzureCLI@2 from .pipeline/vpn-root-rotation.yml.
#
# Order matters: the gateway must trust the new root before the active-version
# secret points at it, or a build that signs in between gets a certificate the
# gateway rejects. The previous root stays trusted so 24h certificates issued
# just before rotation keep working.
#
# The root is a real CA (basicConstraints CA:TRUE, pathlen:0). Key Vault
# certificate policies cannot set basicConstraints, so the root is generated
# with openssl in a private temp dir, imported as a new version of
# ROOT_CERT_NAME (PEM, exportable key, read back by sign-csr.sh), and the local
# key is wiped.
#
# The gateway's root list is changed only by read-modify-write of the live list
# (az network vnet-gateway root-cert create/delete). Redeploying the gateway
# from a template whose root list is stale replaces the live roots and breaks
# every issued client certificate.
#
# Required env:
#   KEY_VAULT, ROOT_CERT_NAME, ROOT_ACTIVE_SECRET, PROFILE_SECRET
#   GATEWAY_RG, GATEWAY_NAME
#
# Optional env:
#   ROOT_SUBJECT         default /CN=mssql-rs-p2s-root
#   ROOT_VALIDITY_DAYS   default 365
#   GATEWAY_ROOT_PREFIX  default rust-p2s-root- (names are <prefix>YYYYMMDD)
#   KEEP_ROOTS           default 2 (new + previous)
#   DRY_RUN              set to 1 to print the plan without changing anything

set -euo pipefail

: "${KEY_VAULT:?}" "${ROOT_CERT_NAME:?}" "${ROOT_ACTIVE_SECRET:?}" "${PROFILE_SECRET:?}"
: "${GATEWAY_RG:?}" "${GATEWAY_NAME:?}"

ROOT_SUBJECT="${ROOT_SUBJECT:-/CN=mssql-rs-p2s-root}"
ROOT_VALIDITY_DAYS="${ROOT_VALIDITY_DAYS:-365}"
GATEWAY_ROOT_PREFIX="${GATEWAY_ROOT_PREFIX:-rust-p2s-root-}"
KEEP_ROOTS="${KEEP_ROOTS:-2}"
DRY_RUN="${DRY_RUN:-0}"

run() {
    if [ "${DRY_RUN}" = "1" ]; then
        echo "DRY_RUN: $*"
    else
        "$@"
    fi
}

live_roots() {
    az network vnet-gateway show --resource-group "${GATEWAY_RG}" --name "${GATEWAY_NAME}" \
        --query "vpnClientConfiguration.vpnClientRootCertificates[].name" -o tsv
}

work="$(mktemp -d "${AGENT_TEMPDIRECTORY:-${TMPDIR:-/tmp}}/vpn-rotate.XXXXXX")"
chmod 700 "${work}"
wipe() {
    if [ -d "${work}" ]; then
        find "${work}" -type f -exec sh -c 'command -v shred >/dev/null && shred -u "$1" || rm -f "$1"' _ {} \;
        rm -rf "${work}"
    fi
}
trap wipe EXIT

root_name="${GATEWAY_ROOT_PREFIX}$(date -u +%Y%m%d)"
mapfile -t before < <(live_roots)
echo "Live gateway roots: ${before[*]:-<none>}"
for r in "${before[@]}"; do
    if [ "${r}" = "${root_name}" ]; then
        echo "ERROR: ${root_name} is already on ${GATEWAY_NAME}; one rotation per day." >&2
        exit 1
    fi
done

echo "=== Generating CA root ${ROOT_SUBJECT} ==="
cat > "${work}/ca.ext" <<'EOF'
[req]
distinguished_name = dn
x509_extensions = ca
prompt = no
[dn]
[ca]
basicConstraints = critical, CA:TRUE, pathlen:0
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
EOF
(
    umask 077
    openssl req -x509 -newkey rsa:4096 -nodes -sha256 -days "${ROOT_VALIDITY_DAYS}" \
        -subj "${ROOT_SUBJECT}" -config "${work}/ca.ext" \
        -keyout "${work}/ca.key" -out "${work}/ca.crt" 2>/dev/null
    cat "${work}/ca.key" "${work}/ca.crt" > "${work}/root.pem"
)
shred_key() { command -v shred >/dev/null && shred -u "$1" || rm -f "$1"; }
shred_key "${work}/ca.key"
openssl x509 -in "${work}/ca.crt" -noout -subject -enddate -fingerprint -sha256
openssl x509 -in "${work}/ca.crt" -noout -ext basicConstraints
openssl x509 -in "${work}/ca.crt" -outform DER -out "${work}/root.der"
base64 < "${work}/root.der" | tr -d '\n' > "${work}/root.b64"

echo "=== Importing as a new version of ${ROOT_CERT_NAME} ==="
cat > "${work}/policy.json" <<'EOF'
{
  "issuerParameters": {"name": "Unknown"},
  "keyProperties": {"exportable": true, "keyType": "RSA", "keySize": 4096, "reuseKey": false},
  "secretProperties": {"contentType": "application/x-pem-file"}
}
EOF
if [ "${DRY_RUN}" = "1" ]; then
    echo "DRY_RUN: az keyvault certificate import --name ${ROOT_CERT_NAME} ..."
    version="<new-version>"
else
    id="$(az keyvault certificate import --vault-name "${KEY_VAULT}" --name "${ROOT_CERT_NAME}" \
        --file "${work}/root.pem" --policy "@${work}/policy.json" --query id -o tsv)"
    version="${id##*/}"
fi
shred_key "${work}/root.pem"
echo "New root version: ${version}"

echo "=== Adding ${root_name} to ${GATEWAY_NAME} ==="
# root-cert create reads the live list and appends to it.
# Pass a DER file: az treats a value containing '/' (common in base64) as a
# path and base64-encodes the file's bytes, so a file of base64 text would be
# encoded twice.
run az network vnet-gateway root-cert create --resource-group "${GATEWAY_RG}" --gateway-name "${GATEWAY_NAME}" \
    --name "${root_name}" --public-cert-data "${work}/root.der" -o none
if [ "${DRY_RUN}" != "1" ]; then
    mapfile -t after < <(live_roots)
    for r in "${before[@]}" "${root_name}"; do
        if ! printf '%s\n' "${after[@]}" | grep -qx "${r}"; then
            echo "ERROR: ${r} is missing from ${GATEWAY_NAME} after adding ${root_name}; not activating." >&2
            exit 1
        fi
    done
    stored="$(az network vnet-gateway show --resource-group "${GATEWAY_RG}" --name "${GATEWAY_NAME}" \
        --query "vpnClientConfiguration.vpnClientRootCertificates[?name=='${root_name}'].publicCertData | [0]" -o tsv \
        | tr -d '\r\n ')"
    if [ "${stored}" != "$(cat "${work}/root.b64")" ]; then
        echo "ERROR: ${root_name} on ${GATEWAY_NAME} does not match the generated root; removing it, not activating." >&2
        az network vnet-gateway root-cert delete --resource-group "${GATEWAY_RG}" \
            --gateway-name "${GATEWAY_NAME}" --name "${root_name}" -o none
        exit 1
    fi
fi

echo "=== Pointing ${ROOT_ACTIVE_SECRET} at ${version} ==="
run az keyvault secret set --vault-name "${KEY_VAULT}" --name "${ROOT_ACTIVE_SECRET}" \
    --value "${version}" -o none

echo "=== Removing all but the newest ${KEEP_ROOTS} ${GATEWAY_ROOT_PREFIX}* roots ==="
mapfile -t roots < <(live_roots | grep "^${GATEWAY_ROOT_PREFIX}" | sort -r)
for i in "${!roots[@]}"; do
    if [ "${i}" -ge "${KEEP_ROOTS}" ]; then
        echo "Removing ${roots[$i]}"
        run az network vnet-gateway root-cert delete --resource-group "${GATEWAY_RG}" \
            --gateway-name "${GATEWAY_NAME}" --name "${roots[$i]}" -o none
    else
        echo "Keeping ${roots[$i]}"
    fi
done
echo "=== Refreshing ${PROFILE_SECRET} ==="
url="$(az network vnet-gateway vpn-client generate --resource-group "${GATEWAY_RG}" --name "${GATEWAY_NAME}" \
    --authentication-method EAPTLS -o tsv)"
curl -sS -f -L -o "${work}/profile.zip" "${url}"
profile="${work}/profile.ovpn"
# The gateway's zip names entries with backslashes (OpenVPN\vpnconfig.ovpn),
# which Linux unzip tools extract as flat file names, so read the entry
# directly. Stored as the raw template minus CRLF; connect.sh fills in the
# $CLIENTCERTIFICATE / $PRIVATEKEY placeholders on the Mac.
python3 - "${work}/profile.zip" > "${profile}" <<'PY' || true
import sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as z:
    for name in z.namelist():
        if name.replace("\\", "/").lower() == "openvpn/vpnconfig.ovpn":
            sys.stdout.write(z.read(name).decode("utf-8").replace("\r", ""))
            break
PY
if [ ! -s "${profile}" ] || ! grep -q '^remote ' "${profile}"; then
    echo "ERROR: generated package has no usable OpenVPN/vpnconfig.ovpn." >&2
    exit 1
fi
current="$(az keyvault secret show --vault-name "${KEY_VAULT}" --name "${PROFILE_SECRET}" --query value -o tsv 2>/dev/null || true)"
if [ "${current}" = "$(cat "${profile}")" ]; then
    echo "Profile unchanged."
else
    run az keyvault secret set --vault-name "${KEY_VAULT}" --name "${PROFILE_SECRET}" \
        --file "${profile}" --encoding utf-8 -o none
    echo "Profile updated."
fi
echo "Rotation complete: active root ${version} (${root_name})."
