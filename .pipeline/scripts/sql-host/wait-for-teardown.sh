#!/usr/bin/env bash
# wait-for-teardown.sh — serve the SQL password to each active consumer through
# a per-consumer key exchange, then wait for its job to finish and publish its
# teardown sentinel. Fail when a dependent job fails so Azure Pipelines reruns
# the SQL host together with that job.
#
# Key exchange: fork PR builds receive no secret variables, so the job-local
# sa password cannot reach consumers as a pipeline variable. Each consumer
# publishes an ephemeral RSA public key as `sql-key-<S>`, where <S> is its full
# teardown sentinel artifact name. For each key that appears, this script
# encrypts SQL_PASSWORD with RSA-OAEP (SHA-256, MGF1 SHA-256) and publishes the
# ciphertext as `sql-cred-<S>/credential.bin`. Only the holder of the private
# key, which never leaves the consumer step, can decrypt it.
#
# Required env:
#   EXPECTED_CONSUMERS    JSON array of {job, sentinel} objects. `job` is the
#                         stage-relative Azure Pipelines timeline identifier,
#                         including a matrix leg when applicable. `sentinel`
#                         is the test job's teardown artifact base name.
#   SYSTEM_STAGENAME      Current stage identifier, used to find timeline jobs.
#   SYSTEM_STAGEATTEMPT   Current stage attempt. Earlier successes are skipped;
#                         earlier failures are awaited for their rerun attempt.
#   SQL_PASSWORD          Job-local sa password to serve.
#   BUILD_BUILDID         Current build id (System.BuildId).
#   SYSTEM_COLLECTIONURI  Org collection URI (e.g. https://dev.azure.com/foo/).
#   SYSTEM_TEAMPROJECT    Project name (System.TeamProject).
#   SYSTEM_ACCESSTOKEN    OAuth token; the calling step must pass it via env:.
#   AGENT_TEMPDIRECTORY   Scratch space for key downloads and ciphertext.
#
# Optional env:
#   SENTINEL_SUFFIX       Appended to every sentinel name (credential
#                         generation + stage attempt), so a rerun never matches
#                         a previous attempt's artifacts.
#   POLL_INTERVAL_SECONDS Default 15.
#   MAX_LIFETIME_MINUTES  Hard cap; default 120 (2h). Fails on expiry so the
#                         SQL host is retried along with unfinished consumers.
#                         Takes precedence over MAX_LIFETIME_SECONDS if both set.
#   MAX_LIFETIME_SECONDS  Same as above but in seconds (legacy).
#
# Exit codes:
#   0  All active dependent jobs succeeded and published their sentinels.
#   1  A dependent job failed, a sentinel was missing, or max-lifetime hit.
#   2  Misconfiguration (missing env, bad URL, invalid password or consumer).

set -euo pipefail

: "${BUILD_BUILDID:?BUILD_BUILDID is required}"
: "${SYSTEM_COLLECTIONURI:?SYSTEM_COLLECTIONURI is required}"
: "${SYSTEM_TEAMPROJECT:?SYSTEM_TEAMPROJECT is required}"
: "${SYSTEM_ACCESSTOKEN:?SYSTEM_ACCESSTOKEN is required (expose via env: in YAML step)}"
: "${AGENT_TEMPDIRECTORY:?AGENT_TEMPDIRECTORY is required}"
: "${SYSTEM_STAGENAME:?SYSTEM_STAGENAME is required}"
: "${SYSTEM_STAGEATTEMPT:?SYSTEM_STAGEATTEMPT is required}"
: "${EXPECTED_CONSUMERS:?EXPECTED_CONSUMERS is required}"

if [[ ! "${SQL_PASSWORD:-}" =~ ^Aa1![A-Za-z0-9]{22}$ ]]; then
    echo "ERROR: SQL_PASSWORD is missing or invalid." >&2
    exit 2
fi
if ! command -v openssl >/dev/null 2>&1; then
    echo "ERROR: openssl is required to serve SQL credentials." >&2
    exit 2
fi

POLL_INTERVAL_SECONDS="${POLL_INTERVAL_SECONDS:-15}"
if [ -n "${MAX_LIFETIME_MINUTES:-}" ]; then
    MAX_LIFETIME_SECONDS=$(( MAX_LIFETIME_MINUTES * 60 ))
fi
MAX_LIFETIME_SECONDS="${MAX_LIFETIME_SECONDS:-7200}"

# Normalise the collection URI to end with exactly one slash.
collection="${SYSTEM_COLLECTIONURI%/}/"
# URL-encode the project name minimally (handle spaces).
project_enc="$(printf '%s' "${SYSTEM_TEAMPROJECT}" | sed 's/ /%20/g')"
url="${collection}${project_enc}/_apis/build/builds/${BUILD_BUILDID}/artifacts?api-version=7.1"
timeline_url="${collection}${project_enc}/_apis/build/builds/${BUILD_BUILDID}/timeline?api-version=7.1"

SENTINEL_SUFFIX="${SENTINEL_SUFFIX:-}"
if [[ ! "${SYSTEM_STAGEATTEMPT}" =~ ^[1-9][0-9]*$ ]]; then
    echo "ERROR: SYSTEM_STAGEATTEMPT must be a positive integer." >&2
    exit 2
fi

# Prints the downloadUrl of artifact $1 from the artifact-list JSON on stdin.
artifact_download_url() {
    ARTIFACT="$1" python3 -c '
import json, os, sys
target = os.environ["ARTIFACT"]
for a in json.load(sys.stdin).get("value", []):
    if a.get("name") == target:
        print(a.get("resource", {}).get("downloadUrl", ""))
        break
'
}

# Encrypts SQL_PASSWORD to the consumer key at download URL $2 and publishes
# it as sql-cred-$1. Returns 0 once published, 1 to retry on the next poll,
# and 2 when the key is unusable (the consumer cannot republish the same name).
serve_credential() {
    local sentinel="$1" key_url="$2"
    local key_artifact="sql-key-${sentinel}" cred_artifact="sql-cred-${sentinel}"
    local work="${AGENT_TEMPDIRECTORY}/${key_artifact}"
    local out="${AGENT_TEMPDIRECTORY}/${cred_artifact}"
    local key_file bits

    rm -rf "${work}" "${out}"
    mkdir -p "${work}/extracted" "${out}" || return 1
    if ! curl -sS -f -L \
            -H "Authorization: Bearer ${SYSTEM_ACCESSTOKEN}" \
            -o "${work}/artifact.zip" \
            "${key_url}" 2>"${work}/curl.err"; then
        echo "WARN: ${key_artifact} download failed; retrying: $(cat "${work}/curl.err")" >&2
        return 1
    fi
    if ! python3 -m zipfile -e "${work}/artifact.zip" "${work}/extracted" 2>/dev/null; then
        echo "##vso[task.logissue type=warning]${key_artifact} is not a valid artifact archive; not serving it."
        return 2
    fi
    key_file="$(find "${work}/extracted" -type f -name key.pem | head -n 1)"
    bits=""
    if [ -n "${key_file}" ]; then
        bits="$(openssl rsa -pubin -in "${key_file}" -noout -text 2>/dev/null \
            | sed -n 's/.*(\([0-9][0-9]*\) bit).*/\1/p' | head -n 1)"
    fi
    if [ -z "${bits}" ] || [ "${bits}" -lt 3072 ]; then
        echo "##vso[task.logissue type=warning]${key_artifact} does not contain an RSA public key of at least 3072 bits; not serving it."
        return 2
    fi
    if ! printf '%s' "${SQL_PASSWORD}" | openssl pkeyutl -encrypt -pubin -inkey "${key_file}" \
            -pkeyopt rsa_padding_mode:oaep -pkeyopt rsa_oaep_md:sha256 -pkeyopt rsa_mgf1_md:sha256 \
            -out "${out}/credential.bin" 2>/dev/null; then
        echo "##vso[task.logissue type=warning]Encrypting the SQL credential to ${key_artifact} failed; not serving it."
        return 2
    fi
    # The agent uploads asynchronously and links the artifact while this step
    # keeps polling; it waits for pending uploads before the step completes.
    echo "##vso[artifact.upload containerfolder=${cred_artifact};artifactname=${cred_artifact}]${out}"
    echo "Served SQL credential to ${sentinel}."
}

echo "=== sql-host/wait-for-teardown.sh ==="
echo "  Build       = ${BUILD_BUILDID}"
echo "  Poll URL    = ${url}"
echo "  Timeline    = ${timeline_url}"
echo "  Poll every  = ${POLL_INTERVAL_SECONDS}s"
echo "  Max wait    = ${MAX_LIFETIME_SECONDS}s"
echo "  Stage       = ${SYSTEM_STAGENAME} (attempt ${SYSTEM_STAGEATTEMPT})"

deadline=$(( $(date +%s) + MAX_LIFETIME_SECONDS ))
declare -A served=()

while :; do
    now="$(date +%s)"
    if [ "${now}" -ge "${deadline}" ]; then
        echo "ERROR: max lifetime (${MAX_LIFETIME_SECONDS}s) reached before dependent jobs completed." >&2
        exit 1
    fi

    # Read both the artifact list and job timeline. Completed jobs are only
    # considered done after their attempt-specific sentinel is visible.
    if ! body="$(curl -sS -f \
            -H "Authorization: Bearer ${SYSTEM_ACCESSTOKEN}" \
            -H "Accept: application/json" \
            "${url}" 2>/tmp/sql-host-curl.err)"; then
        echo "WARN: artifact list HTTP error: $(cat /tmp/sql-host-curl.err)" >&2
        sleep "${POLL_INTERVAL_SECONDS}"
        continue
    fi

    if ! timeline="$(curl -sS -f \
            -H "Authorization: Bearer ${SYSTEM_ACCESSTOKEN}" \
            -H "Accept: application/json" \
            "${timeline_url}" 2>/tmp/sql-host-timeline-curl.err)"; then
        echo "WARN: timeline HTTP error: $(cat /tmp/sql-host-timeline-curl.err)" >&2
        sleep "${POLL_INTERVAL_SECONDS}"
        continue
    fi

    report="$(printf '{"timeline":%s,"artifacts":%s}' "${timeline}" "${body}" \
        | EXPECTED_CONSUMERS="${EXPECTED_CONSUMERS}" \
          SYSTEM_STAGENAME="${SYSTEM_STAGENAME}" \
          SYSTEM_STAGEATTEMPT="${SYSTEM_STAGEATTEMPT}" \
          SENTINEL_SUFFIX="${SENTINEL_SUFFIX}" \
          python3 .pipeline/scripts/sql-host/consumer-state.py)"
    active=()
    waiting=()
    failed=()
    complete=false
    while IFS=$'\t' read -r kind value; do
        case "${kind}" in
            active) active+=( "${value}" ) ;;
            waiting) waiting+=( "${value}" ) ;;
            failed) failed+=( "${value}" ) ;;
            complete) complete="${value}" ;;
            *) echo "ERROR: invalid consumer-state output." >&2; exit 2 ;;
        esac
    done <<< "${report}"

    for s in "${active[@]}"; do
        [ -z "${served[$s]:-}" ] || continue
        key_url="$(printf '%s' "${body}" | artifact_download_url "sql-key-${s}" || true)"
        if [ -n "${key_url}" ]; then
            rc=0
            serve_credential "${s}" "${key_url}" || rc=$?
            case "${rc}" in
                0) served[$s]=served ;;
                2) served[$s]=rejected ;;
            esac
        fi
    done

    if [ "${complete}" = true ]; then
        if [ "${#failed[@]}" -gt 0 ]; then
            printf 'ERROR: dependent job(s) failed: %s\n' "$(IFS='; '; echo "${failed[*]}")" >&2
            exit 1
        fi
        echo "All active dependent jobs succeeded and published their teardown sentinels."
        exit 0
    fi

    remaining=$(( deadline - now ))
    echo "$(date -u +%H:%M:%S) waiting on ${#waiting[@]} dependent job(s); ${remaining}s left."
    for job in "${waiting[@]}"; do
        echo "  - ${job}"
    done
    sleep "${POLL_INTERVAL_SECONDS}"
done
