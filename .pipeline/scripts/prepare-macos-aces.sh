#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# prepare-macos-aces.sh — first step of every macOS job on the ACES pool
# (AcesShared, ImageOverride ACES_VM_SharedPool_Sequoia). Unlike the hosted
# macOS-latest image, ACES has no Azure Pipelines tool cache, so
# UsePythonVersion@0 cannot resolve a version there. This provides Python from
# Homebrew in a venv (Homebrew's own interpreter refuses pip installs under
# PEP 668) and OpenSSL 3 (the system LibreSSL lacks the OAEP options that
# sql-host/poll-for-endpoint.sh uses), plus unixODBC, which hosted images ship and the
# mssql-python ddbc_bindings build needs for sql.h.
#
# Optional env: ACES_PYTHON_VERSION (default 3.13), ACES_INSTALL_PWSH (true to
# install PowerShell when missing), AGENT_TEMPDIRECTORY.

set -euo pipefail

py_ver="${ACES_PYTHON_VERSION:-3.13}"
venv="${AGENT_TEMPDIRECTORY:-/tmp}/aces-python-${py_ver}"

sw_vers || true
uname -m
xcode-select -p || echo "WARN: no Xcode command line tools path"
if ! command -v brew >/dev/null 2>&1; then
    echo "##vso[task.logissue type=error]Homebrew is not installed on this ACES image."
    exit 1
fi
brew --version | head -n 1

export HOMEBREW_NO_AUTO_UPDATE=1
export HOMEBREW_NO_INSTALL_CLEANUP=1
brew install "python@${py_ver}" openssl@3 unixodbc
if [ "${ACES_INSTALL_PWSH:-false}" = "true" ] && ! command -v pwsh >/dev/null 2>&1; then
    brew install --cask powershell
fi

# msodbcsql on arm64 dlopens only <brew>/opt/openssl/lib/libssl.dylib (the
# unversioned alias), see DynamicOpenSSL.cpp SSL_PREFIX in msodbcsql, and
# supports only OpenSSL 1.0, 1.1 and 3. The ACES Sequoia image points that alias
# at openssl@4 (build 200146), so point it at openssl@3 whatever it resolves to.
ssl_alias="$(brew --prefix)/opt/openssl"
ssl3="$(brew --prefix openssl@3)"
if [ "$(cd "${ssl_alias}" 2>/dev/null && pwd -P)" != "$(cd "${ssl3}" && pwd -P)" ]; then
    echo "${ssl_alias} -> $(readlink "${ssl_alias}" || echo missing); repointing it at openssl@3."
    ln -sfn "${ssl3}" "${ssl_alias}"
fi
ls -l "${ssl_alias}" "${ssl_alias}/lib/libssl.dylib"
case "$(cd "${ssl_alias}/lib" && pwd -P)" in
    */openssl@3/*) ;;
    *) echo "##vso[task.logissue type=error]${ssl_alias} does not resolve to openssl@3."; exit 1 ;;
esac

"$(brew --prefix "python@${py_ver}")/bin/python${py_ver}" -m venv --clear "${venv}"
"${venv}/bin/python" -m pip install --quiet --upgrade pip
"${venv}/bin/python" --version

# prependpath takes effect from the next step; later prepends win, so the venv
# goes last to sit in front.
echo "##vso[task.prependpath]$(brew --prefix openssl@3)/bin"
echo "##vso[task.prependpath]${venv}/bin"
echo "##vso[task.setvariable variable=HOMEBREW_NO_AUTO_UPDATE]1"

for tool in curl nc sudo python3; do
    command -v "${tool}" >/dev/null 2>&1 || { echo "##vso[task.logissue type=error]${tool} missing on ACES image."; exit 1; }
done
sudo -n true || echo "##vso[task.logissue type=warning]no passwordless sudo; the VPN connect step will fail."
echo "ACES macOS agent prepared."
