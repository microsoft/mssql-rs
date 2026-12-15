#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# sign-csr.sh — signer side. Runs inside AzureCLI@2 on a trusted x64 agent.
# Waits for the macOS job's CSR, checks its CN, signs a short-lived clientAuth
# certificate with the P2S root from Key Vault, and publishes the certificate
# plus the OpenVPN profile template. The macOS job never talks to Key Vault
# (the vault firewall does not admit ACES agents), and the root key is wiped
# before this script returns.
#
# Required env:
#   CSR_ARTIFACT_NAME, CERT_ARTIFACT_NAME
#   EXPECTED_CN          Exact CN the CSR must carry.
#   KEY_VAULT            Vault holding the root and the profile.
#   ROOT_CERT_NAME       Key Vault certificate (exportable key) used as the CA.
#   ROOT_ACTIVE_SECRET   Secret whose value is the root version to sign with.
#   PROFILE_SECRET       Secret holding the .ovpn template (no cert, no key).
#   plus the artifact-lib.sh env.
#
# Optional env:
#   CERT_VALIDITY_DAYS   default 1
#   CSR_WAIT_SECONDS     default 5400; covers ACES queueing and the mac build.
#   ABORT_ARTIFACT_NAME  The macOS job's teardown sentinel. If it appears
#                        before the CSR, the job failed early; exit cleanly
#                        instead of holding an agent until the timeout.

set -euo pipefail

: "${CSR_ARTIFACT_NAME:?}" "${CERT_ARTIFACT_NAME:?}" "${EXPECTED_CN:?}"
: "${KEY_VAULT:?}" "${ROOT_CERT_NAME:?}" "${ROOT_ACTIVE_SECRET:?}" "${PROFILE_SECRET:?}"

# shellcheck source=.pipeline/scripts/vpn/artifact-lib.sh
. "$(dirname "$0")/artifact-lib.sh"

vpn_check_name "${CSR_ARTIFACT_NAME}"
vpn_check_name "${CERT_ARTIFACT_NAME}"
vpn_check_name "${EXPECTED_CN}"

CERT_VALIDITY_DAYS="${CERT_VALIDITY_DAYS:-1}"
CSR_WAIT_SECONDS="${CSR_WAIT_SECONDS:-5400}"

work="$(mktemp -d "${AGENT_TEMPDIRECTORY}/vpn-signer.XXXXXX")"
chmod 700 "${work}"
wipe() {
    if [ -d "${work}" ]; then
        find "${work}" -type f -exec sh -c 'command -v shred >/dev/null && shred -u "$1" || rm -f "$1"' _ {} \;
        rm -rf "${work}"
    fi
}
trap wipe EXIT

echo "=== Waiting for CSR ${CSR_ARTIFACT_NAME} ==="
rc=0
vpn_wait_and_download "${CSR_ARTIFACT_NAME}" "${work}/csr" "${CSR_WAIT_SECONDS}" "${ABORT_ARTIFACT_NAME:-}" || rc=$?
if [ "${rc}" -eq 2 ]; then
    echo "##vso[task.logissue type=warning]The macOS job finished without requesting a certificate; nothing to sign."
    exit 0
elif [ "${rc}" -ne 0 ]; then
    exit "${rc}"
fi
csr="$(find "${work}/csr" -type f -name client.csr | head -n 1)"
if [ -z "${csr}" ]; then
    echo "ERROR: client.csr not found in ${CSR_ARTIFACT_NAME}." >&2
    exit 1
fi

openssl req -in "${csr}" -noout -verify
subject="$(openssl req -in "${csr}" -noout -subject -nameopt RFC2253)"
subject="${subject#subject=}"
subject="${subject# }"
if [ "${subject}" != "CN=${EXPECTED_CN}" ]; then
    echo "##vso[task.logissue type=error]CSR subject '${subject}' does not match expected 'CN=${EXPECTED_CN}'; refusing to sign."
    exit 1
fi
bits="$(openssl req -in "${csr}" -noout -text | sed -n 's/.*Public-Key: (\([0-9]*\) bit).*/\1/p' | head -n 1)"
if [ -z "${bits}" ] || [ "${bits}" -lt 2048 ]; then
    echo "ERROR: CSR key must be RSA of at least 2048 bits (got '${bits:-unknown}')." >&2
    exit 1
fi
echo "CSR accepted: ${subject} (${bits}-bit)."

echo "=== Reading root from ${KEY_VAULT} ==="
vault_host="${KEY_VAULT}.vault.azure.net"
if ! getent hosts "${vault_host}"; then
    echo "##vso[task.logissue type=error]${vault_host} does not resolve on this agent."
    nslookup "${vault_host}" || true
    cat /etc/resolv.conf || true
    exit 1
fi
curl -sS -o /dev/null -w "vault HTTPS reachable: HTTP %{http_code}\n" --max-time 15 "https://${vault_host}/healthstatus" || true
version="$(az keyvault secret show --vault-name "${KEY_VAULT}" --name "${ROOT_ACTIVE_SECRET}" --query value -o tsv)"
if [[ ! "${version}" =~ ^[0-9a-f]{32}$ ]]; then
    echo "ERROR: ${ROOT_ACTIVE_SECRET} does not hold a Key Vault version id." >&2
    exit 1
fi
echo "Active root version: ${version}"

(
    umask 077
    content_type="$(az keyvault secret show --vault-name "${KEY_VAULT}" --name "${ROOT_CERT_NAME}" \
        --version "${version}" --query contentType -o tsv)"
    az keyvault secret show --vault-name "${KEY_VAULT}" --name "${ROOT_CERT_NAME}" \
        --version "${version}" --query value -o tsv > "${work}/root.secret"
    if [ "${content_type}" = "application/x-pkcs12" ]; then
        base64 -d "${work}/root.secret" > "${work}/root.pfx"
        if ! openssl pkcs12 -in "${work}/root.pfx" -passin pass: -nodes -nocerts -out "${work}/ca.key" 2>/dev/null; then
            openssl pkcs12 -legacy -in "${work}/root.pfx" -passin pass: -nodes -nocerts -out "${work}/ca.key"
        fi
        if ! openssl pkcs12 -in "${work}/root.pfx" -passin pass: -nokeys -clcerts -out "${work}/ca.crt" 2>/dev/null; then
            openssl pkcs12 -legacy -in "${work}/root.pfx" -passin pass: -nokeys -clcerts -out "${work}/ca.crt"
        fi
    else
        openssl pkey -in "${work}/root.secret" -out "${work}/ca.key"
        openssl x509 -in "${work}/root.secret" -out "${work}/ca.crt"
    fi
)
openssl x509 -in "${work}/ca.crt" -noout -subject -enddate

cat > "${work}/client.ext" <<'EOF'
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = clientAuth
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid, issuer
EOF

out="${AGENT_TEMPDIRECTORY}/${CERT_ARTIFACT_NAME}"
rm -rf "${out}"
(umask 077 && mkdir -p "${out}")
openssl x509 -req -in "${csr}" -CA "${work}/ca.crt" -CAkey "${work}/ca.key" \
    -set_serial "0x$(openssl rand -hex 16)" -days "${CERT_VALIDITY_DAYS}" -sha256 \
    -extfile "${work}/client.ext" -out "${out}/client.crt"
wipe
trap - EXIT
openssl x509 -in "${out}/client.crt" -noout -subject -issuer -startdate -enddate -serial

(
    umask 077
    az keyvault secret show --vault-name "${KEY_VAULT}" --name "${PROFILE_SECRET}" --query value -o tsv \
        > "${out}/profile.ovpn.template"
)
if ! grep -q '^remote ' "${out}/profile.ovpn.template"; then
    echo "ERROR: ${PROFILE_SECRET} does not look like an OpenVPN profile (no 'remote' line)." >&2
    exit 1
fi

# The agent uploads asynchronously, so out must outlive this step. The agent
# temp directory is cleaned when the job ends.
echo "##vso[artifact.upload containerfolder=${CERT_ARTIFACT_NAME};artifactname=${CERT_ARTIFACT_NAME}]${out}"
echo "Published ${CERT_ARTIFACT_NAME} for CN=${EXPECTED_CN}."
