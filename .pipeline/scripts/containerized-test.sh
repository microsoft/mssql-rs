#!/bin/bash
set -e
source ~/.cargo/env

update-ca-certificates

# Generate test certificates for mock TDS server TLS tests (if not already present)
echo '==> Generating test certificates for mock TDS server...'
/workspace/scripts/generate_mock_tds_server_certs.sh

# A prior build container does not guarantee a complete cache for frozen metadata.
echo '==> Fetching locked test dependencies...'
cargo fetch --locked

echo '==> Running tests...'
mkdir -p /workspace/target/nextest/ci
# The default profile name embeds %p, so every test process (nextest runs one per
# test) leaves its own ~4 MB .profraw: ~28 GB for this suite, enough to fill the
# agent disk. Without %p, processes of one binary merge into a small pool.
export LLVM_PROFILE_FILE_NAME='workspace-%8m.profraw'
# mssql-odbc is a workspace member but was excluded by the mssql-tds-only filter.
# Include it so its Rust unit tests run and land in the shared JUnit report. Its
# pure-Rust unit tests need no SQL Server; the C++ e2e suite runs separately.
cargo llvm-cov nextest "$@" --frozen --no-report --all-targets --package mssql-tds --package mssql-mock-tds --package mssql-rs --package mssqlodbc --package mssql-sqlcmd --features mssql-rs/arrow,mssql-rs/jiff,mssql-rs/serde,mssql-rs/time --no-fail-fast --profile ci --success-output immediate

echo '==> Generating coverage report...'
cargo llvm-cov report --package mssql-tds --package mssql-mock-tds --package mssql-rs --package mssqlodbc --package mssql-sqlcmd --cobertura --output-path /workspace/target/cobertura.xml
