#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# rotate-root.sh — rotates the P2S VPN root used by the macOS CI jobs. Runs in
# AzureCLI@2 from .pipeline/vpn-root-rotation.yml. Also used once, by hand or
# by a manual run, to bootstrap the first root.
#
# Order matters: the gateway must trust the new root before the active-version
# secret points at it, or a build that signs in between gets a certificate the
# gateway rejects. The previous root stays trusted so 24h certificates issued
# just before rotation keep working.
#
# Required env:
#   KEY_VAULT, ROOT_CERT_NAME, ROOT_ACTIVE_SECRET, PROFILE_SECRET
#   GATEWAY_RG, GATEWAY_NAME
#
# Optional env:
#   ROOT_SUBJECT         default CN=mssql-rs-p2s-root
#   ROOT_VALIDITY_MONTHS default 12
#   GATEWAY_ROOT_PREFIX  default rust-p2s-root-
#   KEEP_ROOTS           default 2 (new + previous)
#   DRY_RUN              set to 1 to print the plan without changing anything

set -euo pipefail

: "${KEY_VAULT:?}" "${ROOT_CERT_NAME:?}" "${ROOT_ACTIVE_SECRET:?}" "${PROFILE_SECRET:?}"
: "${GATEWAY_RG:?}" "${GATEWAY_NAME:?}"

ROOT_SUBJECT="${ROOT_SUBJECT:-CN=mssql-rs-p2s-root}"
ROOT_VALIDITY_MONTHS="${ROOT_VALIDITY_MONTHS:-12}"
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

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

echo "=== Creating a new version of ${ROOT_CERT_NAME} ==="
SUBJECT="${ROOT_SUBJECT}" MONTHS="${ROOT_VALIDITY_MONTHS}" python3 - > "${work}/policy.json" <<'PY'
import json, os
print(json.dumps({
    "issuerParameters": {"name": "Self"},
    "keyProperties": {"exportable": True, "keyType": "RSA", "keySize": 4096, "reuseKey": False},
    "secretProperties": {"contentType": "application/x-pkcs12"},
    "x509CertificateProperties": {
        "subject": os.environ["SUBJECT"],
        # keyCertSign marks the self-signed root as a CA for OpenSSL chain
        # checks; Key Vault policies cannot set basicConstraints.
        "keyUsage": ["keyCertSign", "cRLSign", "digitalSignature"],
        "ekus": [],
        "validityInMonths": int(os.environ["MONTHS"]),
    },
    "lifetimeActions": [],
}))
PY
run az keyvault certificate create --vault-name "${KEY_VAULT}" --name "${ROOT_CERT_NAME}" \
    --policy "@${work}/policy.json" -o none

if [ "${DRY_RUN}" = "1" ]; then
    version="<new-version>"
else
    for _ in $(seq 1 60); do
        status="$(az keyvault certificate pending show --vault-name "${KEY_VAULT}" --name "${ROOT_CERT_NAME}" \
            --query status -o tsv 2>/dev/null || echo completed)"
        [ "${status}" = "completed" ] && break
        if [ "${status}" != "inProgress" ]; then
            echo "ERROR: certificate operation status '${status}'." >&2
            exit 1
        fi
        sleep 5
    done
    az keyvault certificate show --vault-name "${KEY_VAULT}" --name "${ROOT_CERT_NAME}" -o json > "${work}/cert.json"
    version="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"].rstrip("/").split("/")[-1])' "${work}/cert.json")"
    python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["cer"])' "${work}/cert.json" > "${work}/root.b64"
    base64 -d "${work}/root.b64" | openssl x509 -inform DER -noout -subject -enddate -fingerprint -sha256
fi
echo "New root version: ${version}"

root_name="${GATEWAY_ROOT_PREFIX}$(date -u +%Y%m%d%H%M)"
echo "=== Adding ${root_name} to ${GATEWAY_NAME} ==="
if [ "${DRY_RUN}" = "1" ]; then
    echo "DRY_RUN: az network vnet-gateway root-cert create --name ${root_name} ..."
else
    az network vnet-gateway root-cert create --resource-group "${GATEWAY_RG}" --gateway-name "${GATEWAY_NAME}" \
        --name "${root_name}" --public-cert-data "$(tr -d '\n' < "${work}/root.b64")" -o none
fi

echo "=== Pointing ${ROOT_ACTIVE_SECRET} at ${version} ==="
run az keyvault secret set --vault-name "${KEY_VAULT}" --name "${ROOT_ACTIVE_SECRET}" \
    --value "${version}" -o none

echo "=== Removing all but the newest ${KEEP_ROOTS} ${GATEWAY_ROOT_PREFIX}* roots ==="
mapfile -t roots < <(az network vnet-gateway show --resource-group "${GATEWAY_RG}" --name "${GATEWAY_NAME}" \
    --query "vpnClientConfiguration.vpnClientRootCertificates[].name" -o tsv \
    | grep "^${GATEWAY_ROOT_PREFIX}" | sort -r)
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
python3 -m zipfile -e "${work}/profile.zip" "${work}/profile"
profile="${work}/profile/OpenVPN/vpnconfig.ovpn"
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
