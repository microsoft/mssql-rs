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
# If setting ROOT_ACTIVE_SECRET reports an error, the script stops before
# pruning and leaves both roots trusted: Key Vault may have accepted the write.
# Read ROOT_ACTIVE_SECRET to confirm which version is active. Do not remove
# the new root if it may have signed client certificates. A same-day retry
# refuses while the new root is present; rerun on a later UTC day and let
# normal retention remove it when safe.
#
# The root is a real CA (basicConstraints CA:TRUE, pathlen:0). Key Vault
# certificate policies cannot set basicConstraints, so the root is generated
# with openssl in a private temp dir, imported as a new version of
# ROOT_CERT_NAME (PEM, exportable key, read back by the CI signer job), and
# the local key is wiped.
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
#   PRUNE_GRACE_HOURS    default 25 (client cert lifetime 24h + 1h margin); a
#                        root active within this window is never removed
#   SKIP_WRITES          set to 1 to make no writes: every read and safety
#                        check still runs, and each write is logged instead
#
# Both modes need SYSTEM_ACCESSTOKEN plus the predefined SYSTEM_COLLECTIONURI,
# SYSTEM_TEAMPROJECTID, SYSTEM_DEFINITIONID and BUILD_BUILDID to check that no
# other rotation is running.

set -euo pipefail

: "${KEY_VAULT:?}" "${ROOT_CERT_NAME:?}" "${ROOT_ACTIVE_SECRET:?}" "${PROFILE_SECRET:?}"
: "${GATEWAY_RG:?}" "${GATEWAY_NAME:?}"

ROOT_SUBJECT="${ROOT_SUBJECT:-/CN=mssql-rs-p2s-root}"
ROOT_VALIDITY_DAYS="${ROOT_VALIDITY_DAYS:-365}"
GATEWAY_ROOT_PREFIX="${GATEWAY_ROOT_PREFIX:-rust-p2s-root-}"
KEEP_ROOTS="${KEEP_ROOTS:-2}"
PRUNE_GRACE_HOURS="${PRUNE_GRACE_HOURS:-25}"
SKIP_WRITES="${SKIP_WRITES:-0}"

# The only place SKIP_WRITES is read for writes. A skipped write's planned
# result is recorded in the PLANNED_* variables, and the read helpers below
# overlay it, so every later check sees the state a real run would see.
writes_enabled() { [ "${SKIP_WRITES}" != "1" ]; }
write() {
    if writes_enabled; then
        "$@"
    else
        echo "skipWrites: would run: $*"
    fi
}
PLANNED_ROOT_NAME=""
PLANNED_ROOT_DATA=""
PLANNED_ACTIVE_VERSION=""

live_roots() {
    az network vnet-gateway show --resource-group "${GATEWAY_RG}" --name "${GATEWAY_NAME}" \
        --query "vpnClientConfiguration.vpnClientRootCertificates[].name" -o tsv
}

# read_roots <array-name>: a failed az call must abort the script, which
# mapfile over a process substitution would hide.
read_roots() {
    local -n into="$1"
    local out
    out="$(live_roots)"
    into=()
    if [ -n "${out}" ]; then
        mapfile -t into <<<"${out}"
    fi
    if [ -n "${PLANNED_ROOT_NAME}" ] && ! printf '%s\n' "${into[@]}" | grep -qx -- "${PLANNED_ROOT_NAME}"; then
        into+=("${PLANNED_ROOT_NAME}")
    fi
}

root_data() {
    if [ -n "${PLANNED_ROOT_NAME}" ] && [ "$1" = "${PLANNED_ROOT_NAME}" ]; then
        printf '%s' "${PLANNED_ROOT_DATA}"
        return
    fi
    az network vnet-gateway show --resource-group "${GATEWAY_RG}" --name "${GATEWAY_NAME}" \
        --query "vpnClientConfiguration.vpnClientRootCertificates[?name=='$1'].publicCertData | [0]" -o tsv \
        | tr -d '\r\n '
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

# Two overlapping real runs can both pass the same-day check below, and
# root-cert create replaces a same-named root, so one run could swap out the
# other's root before it is activated. Refuse while any other run of this
# pipeline that writes is queued or running: whichever run checks second sees
# the first, and two runs that check together both refuse. A run that skips
# writes cannot collide, so it only reports.
: "${SYSTEM_ACCESSTOKEN:?SYSTEM_ACCESSTOKEN is required to check for concurrent rotations}"
: "${SYSTEM_COLLECTIONURI:?}" "${SYSTEM_TEAMPROJECTID:?}" "${SYSTEM_DEFINITIONID:?}" "${BUILD_BUILDID:?}"
builds="$(curl -sS -f --connect-timeout 10 --max-time 60 \
    -H "Authorization: Bearer ${SYSTEM_ACCESSTOKEN}" \
    "${SYSTEM_COLLECTIONURI%/}/${SYSTEM_TEAMPROJECTID}/_apis/build/builds?definitions=${SYSTEM_DEFINITIONID}&statusFilter=inProgress,notStarted,cancelling&api-version=7.1")"
others="$(BUILD_BUILDID="${BUILD_BUILDID}" python3 -c '
import json, os, sys
me = int(os.environ["BUILD_BUILDID"])
for b in json.load(sys.stdin)["value"]:
    if b["id"] != me and str((b.get("templateParameters") or {}).get("skipWrites", "false")).lower() != "true":
        print(b["id"])
' <<<"${builds}")"
if [ -z "${others}" ]; then
    echo "No other active rotation runs."
elif ! writes_enabled; then
    echo "skipWrites: a run that writes would refuse; other active rotation run(s): $(echo ${others} | tr ' ' ',')"
else
    echo "ERROR: another rotation run is active ($(echo ${others} | tr ' ' ',')); refusing to rotate concurrently." >&2
    exit 1
fi

root_name="${GATEWAY_ROOT_PREFIX}$(date -u +%Y%m%d)"
read_roots before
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
if writes_enabled; then
    id="$(az keyvault certificate import --vault-name "${KEY_VAULT}" --name "${ROOT_CERT_NAME}" \
        --file "${work}/root.pem" --policy "@${work}/policy.json" --query id -o tsv)"
    version="${id##*/}"
else
    echo "skipWrites: would run: az keyvault certificate import --vault-name ${KEY_VAULT} --name ${ROOT_CERT_NAME} ..."
    version="planned-$(date -u +%s)"
fi
shred_key "${work}/root.pem"
echo "New root version: ${version}"

echo "=== Adding ${root_name} to ${GATEWAY_NAME} ==="
# root-cert create reads the live list and appends to it.
# Pass a DER file: az treats a value containing '/' (common in base64) as a
# path and base64-encodes the file's bytes, so a file of base64 text would be
# encoded twice.
write az network vnet-gateway root-cert create --resource-group "${GATEWAY_RG}" --gateway-name "${GATEWAY_NAME}" \
    --name "${root_name}" --public-cert-data "${work}/root.der" -o none
writes_enabled || { PLANNED_ROOT_NAME="${root_name}"; PLANNED_ROOT_DATA="$(cat "${work}/root.b64")"; }
read_roots after
for r in "${before[@]}" "${root_name}"; do
    if ! printf '%s\n' "${after[@]}" | grep -qx "${r}"; then
        echo "ERROR: ${r} is missing from ${GATEWAY_NAME} after adding ${root_name}; not activating." >&2
        exit 1
    fi
done
stored="$(root_data "${root_name}")"
if [ "${stored}" != "$(cat "${work}/root.b64")" ]; then
    echo "ERROR: ${root_name} on ${GATEWAY_NAME} does not match the generated root; removing it, not activating." >&2
    write az network vnet-gateway root-cert delete --resource-group "${GATEWAY_RG}" \
        --gateway-name "${GATEWAY_NAME}" --name "${root_name}" -o none
    exit 1
fi

echo "=== Pointing ${ROOT_ACTIVE_SECRET} at ${version} ==="
write az keyvault secret set --vault-name "${KEY_VAULT}" --name "${ROOT_ACTIVE_SECRET}" \
    --value "${version}" -o none
writes_enabled || PLANNED_ACTIVE_VERSION="${version}"

echo "=== Removing all but the newest ${KEEP_ROOTS} ${GATEWAY_ROOT_PREFIX}* roots ==="
# Newest-by-name is not enough: two rotations under 24h apart, or a failed run
# that added a root but never activated it, would push the previously active
# root out while client certificates it signed are still valid. Each version
# of ROOT_ACTIVE_SECRET names a root; a root stops being active when the next
# version is created. Keep the active root and every root that stopped being
# active less than PRUNE_GRACE_HOURS ago.
grace_seconds=$(( PRUNE_GRACE_HOURS * 3600 ))
now="$(date -u +%s)"
history="$(az keyvault secret list-versions --vault-name "${KEY_VAULT}" --name "${ROOT_ACTIVE_SECRET}" \
    --query "sort_by([], &attributes.created)[].[id, attributes.created]" -o tsv)"
secret_ids=()
secret_created=()
while IFS=$'\t' read -r sid created; do
    [ -n "${sid}" ] || continue
    secret_ids+=("${sid}")
    secret_created+=("$(date -u -d "${created}" +%s)")
done <<<"${history}"
if [ -n "${PLANNED_ACTIVE_VERSION}" ]; then
    secret_ids+=("planned")
    secret_created+=("${now}")
fi
protected_data=()
last=$(( ${#secret_ids[@]} - 1 ))
for i in "${!secret_ids[@]}"; do
    if [ "${i}" -lt "${last}" ] && [ $(( now - secret_created[i + 1] )) -ge "${grace_seconds}" ]; then
        continue
    fi
    if [ "${secret_ids[$i]}" = "planned" ]; then
        cert_version="${PLANNED_ACTIVE_VERSION}"
        protected_data+=("${PLANNED_ROOT_DATA}")
    else
        cert_version="$(az keyvault secret show --id "${secret_ids[$i]}" --query value -o tsv | tr -d '\r\n ')"
        protected_data+=("$(az keyvault certificate show --vault-name "${KEY_VAULT}" --name "${ROOT_CERT_NAME}" \
            --version "${cert_version}" --query cer -o tsv | tr -d '\r\n ')")
    fi
    echo "Protecting root version ${cert_version} (active within the last ${PRUNE_GRACE_HOURS}h)"
done
read_roots live
roots=()
for r in "${live[@]}"; do
    case "${r}" in "${GATEWAY_ROOT_PREFIX}"*) roots+=("${r}") ;; esac
done
if [ "${#roots[@]}" -gt 0 ]; then
    mapfile -t roots < <(printf '%s\n' "${roots[@]}" | sort -r)
fi
keep=()
unmatched=("${protected_data[@]}")
for i in "${!roots[@]}"; do
    data="$(root_data "${roots[$i]}")"
    is_protected=0
    for j in "${!unmatched[@]}"; do
        if [ "${unmatched[$j]}" = "${data}" ]; then
            is_protected=1
            unset 'unmatched[j]'
        fi
    done
    if [ "${i}" -lt "${KEEP_ROOTS}" ] || [ "${is_protected}" = "1" ]; then
        keep+=("${roots[$i]}")
    fi
done
if [ "${#unmatched[@]}" -gt 0 ]; then
    # A recently active root that cannot be matched to a gateway root makes the
    # prune unsafe to judge; leave every root in place.
    echo "##vso[task.logissue type=warning]${#unmatched[@]} recently active root(s) not found on ${GATEWAY_NAME}; skipping pruning."
    keep=("${roots[@]}")
fi
for r in "${roots[@]}"; do
    if printf '%s\n' "${keep[@]}" | grep -qx -- "${r}"; then
        echo "Keeping ${r}"
    else
        echo "Removing ${r}"
        write az network vnet-gateway root-cert delete --resource-group "${GATEWAY_RG}" \
            --gateway-name "${GATEWAY_NAME}" --name "${r}" -o none
    fi
done
echo "=== Refreshing ${PROFILE_SECRET} ==="
url="$(az network vnet-gateway vpn-client generate --resource-group "${GATEWAY_RG}" --name "${GATEWAY_NAME}" \
    --authentication-method EAPTLS -o tsv)"
curl -sS -f -L -o "${work}/profile.zip" "${url}"
profile="${work}/profile.ovpn"
# The gateway's zip names entries with backslashes (OpenVPN\vpnconfig.ovpn),
# which Linux unzip tools extract as flat file names, so read the entry
# directly. Stored as the raw template minus CRLF; the macOS CI job fills in
# the $CLIENTCERTIFICATE / $PRIVATEKEY placeholders on the Mac.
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
    write az keyvault secret set --vault-name "${KEY_VAULT}" --name "${PROFILE_SECRET}" \
        --file "${profile}" --encoding utf-8 -o none
    echo "Profile updated."
fi
echo "Rotation complete: active root ${version} (${root_name})."
