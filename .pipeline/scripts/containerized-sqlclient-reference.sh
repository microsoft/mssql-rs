#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# Runs mssql-mock-tds's Microsoft.Data.SqlClient reference check, unencrypted and
# over TLS, inside the Ubuntu build container, which ships cargo but not .NET.
# packages.microsoft.com has no .NET 10 SDK for Ubuntu 22.04, so use the official
# install script and the ICU and Kerberos libraries .NET loads at run time.

set -euo pipefail

source ~/.cargo/env

export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends ca-certificates curl libgssapi-krb5-2 libicu70
rm -rf /var/lib/apt/lists/*

curl -fsSL https://dot.net/v1/dotnet-install.sh -o /tmp/dotnet-install.sh
bash /tmp/dotnet-install.sh --channel 10.0 --install-dir /opt/dotnet --no-path
export DOTNET_ROOT=/opt/dotnet
export PATH="$DOTNET_ROOT:$PATH"
export DOTNET_CLI_TELEMETRY_OPTOUT=1
export DOTNET_NOLOGO=1
dotnet --version

# A prior build container does not guarantee a complete cache for frozen metadata.
cargo fetch --locked

# The TLS run serves the mock's self-signed test certificate; another step's copy
# would make this one depend on that step.
/workspace/scripts/generate_mock_tds_server_certs.sh

cargo nextest run --frozen --package mssql-mock-tds --test sqlclient_reference \
  --run-ignored only --no-tests=fail --profile sqlclient-reference --no-fail-fast
