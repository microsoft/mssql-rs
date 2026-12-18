#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

vpn_read_pid() {
    local pid
    pid="$(sudo cat "$1")" && [[ "${pid}" =~ ^[1-9][0-9]*$ ]] || return 1
    printf '%s\n' "${pid}"
}

# Returns 1 for a gone or exited process, 2 if inspection fails.
vpn_process_identity() {
    local pid="$1" output result=0 state uid identity
    output="$(LC_ALL=C python3 -c '
import subprocess
import sys

try:
    sys.exit(subprocess.run(
        ["ps", "-ww", "-p", sys.argv[1], "-o", "stat=", "-o", "uid=", "-o", "lstart=", "-o", "command="],
        timeout=2,
    ).returncode)
except subprocess.TimeoutExpired:
    sys.exit("ps timed out")
' "${pid}" 2>&1)" || result=$?
    if [ "${result}" -eq 1 ] && [ -z "${output}" ]; then
        return 1
    fi
    read -r state uid identity <<< "${output}"
    if [ "${result}" -ne 0 ] || [[ "${output}" == *$'\n'* ]] ||
        ! [[ "${state}" =~ ^[DIRSTUZ][^[:space:]]*$ && "${uid}" =~ ^[0-9]+$ && -n "${identity}" ]]; then
        return 2
    fi
    [[ "${state}" != Z* ]] || return 1
    printf '%s %s %s\n' "${pid}" "${uid}" "${identity}"
}

vpn_is_job_openvpn() {
    local dir="$1" identity="$2"
    [[ "${identity}" == *" --config ${dir}/mssql-rs.ovpn --daemon mssql-rs-vpn --writepid ${dir}/openvpn.pid --log ${dir}/openvpn.log" ]]
}

vpn_record_identity() {
    local dir="$1" pidfile="$1/openvpn.pid" attempt pid identity
    for ((attempt=0; attempt<=5; attempt++)); do
        if [ -f "${pidfile}" ] && pid="$(vpn_read_pid "${pidfile}")" &&
            identity="$(vpn_process_identity "${pid}")"; then
            vpn_is_job_openvpn "${dir}" "${identity}" || return 1
            (umask 077; printf '%s\n' "${identity}" > "${dir}/openvpn.identity")
            return $?
        fi
        if [ "${attempt}" -lt 5 ]; then
            sleep 1
        fi
    done
    return 1
}
