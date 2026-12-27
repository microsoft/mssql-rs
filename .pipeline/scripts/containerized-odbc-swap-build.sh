#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# Build just the mssql-odbc cdylib (mssqlodbc.so) inside the Linux build
# container and stage it into a drop directory, for the job that swaps it in for
# the driver mssql-python bundles (see swap-mssql-python-odbc-driver.sh).
#
# This is deliberately narrower than containerized-odbc-build.sh: that script
# also builds the C++ gtest e2e binaries and so needs cmake and the unixODBC dev
# headers. Here only the Rust cdylib is wanted, which needs neither.
#
# Env:
#   ODBC_DROP_DIR     Drop directory to stage into (default: /workspace/odbc-swap-drop).

set -euo pipefail

source ~/.cargo/env

DROP_DIR="${ODBC_DROP_DIR:-/workspace/odbc-swap-drop}"

# The container runs as root, so anything it wrote on a previous run is
# root-owned on the agent and cannot be cleaned host-side without sudo.
rm -rf "$DROP_DIR"
mkdir -p "$DROP_DIR"

# Clean only mssqlodbc's release artifacts so Cargo always invokes rustc (never
# skipping as Fresh) and the `-C lto` check below runs on every invocation.
cargo clean --release -p mssqlodbc

BUILD_LOG="$(mktemp "${TMPDIR:-/tmp}/mssqlodbc-lto-build.XXXXXX")"
trap 'rm -f "$BUILD_LOG"' EXIT

rc=0
cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -v 2>&1 | tee "$BUILD_LOG" >&2 || rc=$?
if [ "$rc" -ne 0 ]; then
  exit "$rc"
fi

# Verify Cargo actually passed effective full LTO (`-C lto`) and exclusive
# `cdylib` crate-type to rustc for mssqlodbc (guards against
# rust-lang/cargo#4611 / #14612 and later RUSTFLAGS overrides).
RUSTC_LINE="$(grep -E 'Running `[^`]*--crate-name([[:space:]]+|=)mssqlodbc([[:space:]`]|$)' "$BUILD_LOG" | tail -n 1 || true)"
if [ -z "$RUSTC_LINE" ]; then
  echo "ERROR: could not find rustc invocation for --crate-name mssqlodbc in cargo -v output" >&2
  exit 1
fi
RUSTC_CMD="${RUSTC_LINE#*\`}"
RUSTC_CMD="${RUSTC_CMD%\`*}"

effective_lto=""
has_cdylib=0
other_crate_types=()
read -r -a rustc_tokens <<< "$RUSTC_CMD"
i=0
while [ "$i" -lt "${#rustc_tokens[@]}" ]; do
  tok="${rustc_tokens[$i]//\"/}"
  tok="${tok//\'/}"
  case "$tok" in
    -C|--codegen)
      i=$((i + 1))
      if [ "$i" -lt "${#rustc_tokens[@]}" ]; then
        cval="${rustc_tokens[$i]//\"/}"
        cval="${cval//\'/}"
        case "$cval" in
          lto) effective_lto="fat" ;;
          lto=*) effective_lto="${cval#lto=}" ;;
        esac
      fi
      ;;
    -C*)
      cval="${tok#-C}"
      case "$cval" in
        lto) effective_lto="fat" ;;
        lto=*) effective_lto="${cval#lto=}" ;;
      esac
      ;;
    --codegen=*)
      cval="${tok#--codegen=}"
      case "$cval" in
        lto) effective_lto="fat" ;;
        lto=*) effective_lto="${cval#lto=}" ;;
      esac
      ;;
    --crate-type)
      i=$((i + 1))
      if [ "$i" -lt "${#rustc_tokens[@]}" ]; then
        ctval="${rustc_tokens[$i]//\"/}"
        ctval="${ctval//\'/}"
        IFS=',' read -r -a cts <<< "$ctval"
        for ct in "${cts[@]}"; do
          if [ "$ct" = "cdylib" ]; then
            has_cdylib=1
          elif [ -n "$ct" ]; then
            other_crate_types+=("$ct")
          fi
        done
      fi
      ;;
    --crate-type=*)
      ctval="${tok#--crate-type=}"
      IFS=',' read -r -a cts <<< "$ctval"
      for ct in "${cts[@]}"; do
        if [ "$ct" = "cdylib" ]; then
          has_cdylib=1
        elif [ -n "$ct" ]; then
          other_crate_types+=("$ct")
        fi
      done
      ;;
  esac
  i=$((i + 1))
done

case "$effective_lto" in
  fat|yes|true|y) ;;
  *)
    echo "ERROR: mssqlodbc release rustc effective LTO is '${effective_lto:-unset}', expected full LTO (-C lto): $RUSTC_LINE" >&2
    exit 1
    ;;
esac
if [ "${#other_crate_types[@]}" -gt 0 ]; then
  echo "ERROR: mssqlodbc release rustc invocation included non-cdylib crate-type(s) (${other_crate_types[*]}): $RUSTC_LINE" >&2
  exit 1
fi
if [ "$has_cdylib" -ne 1 ]; then
  echo "ERROR: mssqlodbc release rustc invocation did not emit --crate-type cdylib: $RUSTC_LINE" >&2
  exit 1
fi
echo "Verified mssqlodbc release LTO rustc invocation: $RUSTC_LINE"

DRIVER_PATH="$(bash mssql-odbc/scripts/finalize-artifact.sh release)"
cp "$DRIVER_PATH" "$DROP_DIR/"
ls -la "$DROP_DIR"
