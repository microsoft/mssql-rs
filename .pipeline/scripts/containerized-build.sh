#!/bin/bash
set -e
source ~/.cargo/env

# Update CA certificates in container
update-ca-certificates

# Verify certificate
openssl verify -CAfile /etc/ssl/certs/ca-certificates.crt /workspace/mssql.crt || true

# Generate test certificates for mock TDS server TLS tests
echo '==> Generating test certificates for mock TDS server...'
/workspace/scripts/generate_mock_tds_server_certs.sh

# Fetch dependencies
echo '==> Fetching crates...'
cargo fetch

# Fetch mssql-py-core dependencies (it's outside workspace)
echo '==> Fetching mssql-py-core crates...'
cd mssql-py-core
cargo fetch
cd ..

# Build based on BUILD_TYPE
if [ "$BUILD_TYPE" = "Debug" ] || [ "$BUILD_TYPE" = "Both" ]; then
  echo '==> Building debug...'
  cargo build --frozen
  bash mssql-odbc/scripts/finalize-artifact.sh debug
fi

if [ "$BUILD_TYPE" = "Release" ] || [ "$BUILD_TYPE" = "Both" ]; then
  echo '==> Building release...'
  # Unpublished workspace compile smoke check (falls back to codegen-units = 1
  # without LTO). Shipped Linux mssqlodbc drops build via `cargo rustc --release
  # --lib --crate-type cdylib` in build_e2e.sh, build-odbc-driver-only.sh, and
  # containerized-odbc-swap-build.sh.
  cargo build --frozen --release
  bash mssql-odbc/scripts/finalize-artifact.sh release
fi

# Compile fixtures need Cargo and build headers, which archive-only runners lack.
if [ "$IS_PR_BUILD" != "true" ]; then
  cargo nextest run --frozen --package mssql-rs --test data_api_compile --features mssql-rs/arrow,mssql-rs/jiff,mssql-rs/serde,mssql-rs/time --no-fail-fast --profile ci --success-output immediate
fi

# Only non-PR distro test stages consume the uninstrumented archive.
if [ "$IS_PR_BUILD" != "true" ]; then
  echo '==> Creating nextest archive...'
  cd mssql-tds
  cargo nextest archive --archive-file tdslib-nextest.tar.zst --package mssql-tds --package mssql-mock-tds --package mssql-rs --features mssql-rs/arrow,mssql-rs/jiff,mssql-rs/serde,mssql-rs/time
  mv tdslib-nextest.tar.zst /workspace/
  cd ..
fi

# Verify fuzz targets compile (PR builds only)
if [ "$IS_PR_BUILD" = "true" ]; then
  # Nightly rustc 543beefeb fails to compile asn1-rs 0.7.2 (microsoft/mssql-rs#1219).
  # Keep in sync with build-template.yml and fuzz-template.yml.
  fuzz_toolchain=nightly-2026-12-27
  echo "==> Installing $fuzz_toolchain for fuzz build check..."
  rustup toolchain install "$fuzz_toolchain" --profile minimal
  echo '==> Checking fuzz targets compile...'
  RUSTFLAGS="--cfg fuzzing" cargo "+$fuzz_toolchain" check --manifest-path mssql-tds/fuzz/Cargo.toml
  RUSTFLAGS="--cfg fuzzing" cargo "+$fuzz_toolchain" check --manifest-path mssql-odbc/fuzz/Cargo.toml
  echo '==> Fuzz build check passed.'
fi
