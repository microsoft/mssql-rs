#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# new-csr.sh — macOS side, step 1. Generates the VPN client key on this agent
# and publishes only the CSR. The key never leaves the agent; the signer job
# returns a 24h certificate for it (see sign-csr.sh).
#
# Required env:
#   VPN_CN             Subject CN; the signer refuses any other value.
#   VPN_KEY_DIR        Directory for the private key (created 0700).
#   CSR_ARTIFACT_NAME  Artifact name the signer polls for.
#   AGENT_TEMPDIRECTORY

set -euo pipefail

: "${VPN_CN:?VPN_CN is required}"
: "${VPN_KEY_DIR:?VPN_KEY_DIR is required}"
: "${CSR_ARTIFACT_NAME:?CSR_ARTIFACT_NAME is required}"
: "${AGENT_TEMPDIRECTORY:?AGENT_TEMPDIRECTORY is required}"

for name in "${VPN_CN}" "${CSR_ARTIFACT_NAME}"; do
    if [[ ! "${name}" =~ ^[A-Za-z0-9_.-]+$ ]]; then
        echo "ERROR: invalid name '${name}'." >&2
        exit 1
    fi
done

openssl version
rm -rf "${VPN_KEY_DIR}"
(umask 077 && mkdir -p "${VPN_KEY_DIR}")
(umask 077 && openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 \
    -out "${VPN_KEY_DIR}/client.key")

csr_dir="${AGENT_TEMPDIRECTORY}/${CSR_ARTIFACT_NAME}"
rm -rf "${csr_dir}"
mkdir -p "${csr_dir}"
openssl req -new -key "${VPN_KEY_DIR}/client.key" -subj "/CN=${VPN_CN}" -sha256 \
    -out "${csr_dir}/client.csr"
openssl req -in "${csr_dir}/client.csr" -noout -subject

# The agent uploads asynchronously, so csr_dir must outlive this step.
echo "##vso[artifact.upload containerfolder=${CSR_ARTIFACT_NAME};artifactname=${CSR_ARTIFACT_NAME}]${csr_dir}"
echo "Published CSR for CN=${VPN_CN} as ${CSR_ARTIFACT_NAME}."
