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

# Fail closed before invoking cargo if an external rustc wrapper is already
# configured: an opaque wrapper could run during `cargo clean` probes, append
# `-C lto=off` after our argv capture, or displace our RUSTC_WORKSPACE_WRAPPER.
for wrapper_var in \
  RUSTC_WRAPPER CARGO_BUILD_RUSTC_WRAPPER \
  RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER; do
  if [ -n "${!wrapper_var:-}" ]; then
    echo "ERROR: refusing to build with pre-existing ${wrapper_var}=${!wrapper_var}; unset it so the LTO argv guard observes final rustc flags" >&2
    exit 1
  fi
done

# Clean only mssqlodbc's release artifacts so Cargo always invokes rustc (never
# skipping as Fresh) and the `-C lto` check below runs on every invocation.
cargo clean --release -p mssqlodbc

# Capture exact OS-level rustc argv via RUSTC_WORKSPACE_WRAPPER so quoted
# values like `--cfg 'note="real -C lto value"'` can never split or spoof flags.
WRAPPER_DIR="$(mktemp -d "${TMPDIR:-/tmp}/mssqlodbc-lto-wrapper.XXXXXX")"
trap 'rm -rf "$WRAPPER_DIR"' EXIT
ARGV_FILE="$WRAPPER_DIR/mssqlodbc-rustc-argv.bin"
WRAPPER_SCRIPT="$WRAPPER_DIR/rustc-wrapper.sh"
cat > "$WRAPPER_SCRIPT" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
is_mssqlodbc=0
i=2
while [ "$i" -le "$#" ]; do
  arg="${!i}"
  if [ "$arg" = "--crate-name" ]; then
    next=$((i + 1))
    if [ "$next" -le "$#" ] && [ "${!next}" = "mssqlodbc" ]; then
      is_mssqlodbc=1
      break
    fi
  elif [ "$arg" = "--crate-name=mssqlodbc" ]; then
    is_mssqlodbc=1
    break
  fi
  i=$((i + 1))
done
if [ "$is_mssqlodbc" -eq 1 ]; then
  printf '%s\0' "$#" "$@" >> "$MSSQLODBC_RUSTC_ARGV_FILE"
fi
exec "$@"
EOF
chmod +x "$WRAPPER_SCRIPT"

rc=0
MSSQLODBC_RUSTC_ARGV_FILE="$ARGV_FILE" \
RUSTC_WORKSPACE_WRAPPER="$WRAPPER_SCRIPT" \
  cargo rustc --release -p mssqlodbc --lib --crate-type cdylib -v || rc=$?
if [ "$rc" -ne 0 ]; then
  exit "$rc"
fi

# Verify every recorded mssqlodbc rustc invocation used effective full LTO
# (`-C lto`) and exclusive `--crate-type cdylib` (guards against
# rust-lang/cargo#4611 / #14612 and later RUSTFLAGS overrides).
if [ ! -s "$ARGV_FILE" ]; then
  echo "ERROR: rustc was never invoked for --crate-name mssqlodbc" >&2
  exit 1
fi

invocations=0
exec 3< "$ARGV_FILE"
while IFS= read -r -d '' argc <&3; do
  invocations=$((invocations + 1))
  argv=()
  for ((k = 0; k < argc; k++)); do
    IFS= read -r -d '' arg <&3
    argv+=("$arg")
  done

  effective_lto=""
  has_cdylib=0
  other_crate_types=()
  i=1
  while [ "$i" -lt "${#argv[@]}" ]; do
    tok="${argv[$i]}"
    case "$tok" in
      -C|--codegen)
        i=$((i + 1))
        if [ "$i" -lt "${#argv[@]}" ]; then
          cval="${argv[$i]}"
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
        if [ "$i" -lt "${#argv[@]}" ]; then
          IFS=',' read -r -a cts <<< "${argv[$i]}"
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
        IFS=',' read -r -a cts <<< "${tok#--crate-type=}"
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
    fat|yes|true|y|on) ;;
    *)
      echo "ERROR: mssqlodbc release rustc effective LTO is '${effective_lto:-unset}', expected full LTO (-C lto)" >&2
      exec 3<&-
      exit 1
      ;;
  esac
  if [ "${#other_crate_types[@]}" -gt 0 ]; then
    echo "ERROR: mssqlodbc release rustc invocation included non-cdylib crate-type(s) (${other_crate_types[*]})" >&2
    exec 3<&-
    exit 1
  fi
  if [ "$has_cdylib" -ne 1 ]; then
    echo "ERROR: mssqlodbc release rustc invocation did not emit --crate-type cdylib" >&2
    exec 3<&-
    exit 1
  fi
done
exec 3<&-
echo "Verified $invocations mssqlodbc release rustc invocation(s): effective full LTO (-C lto) and exclusive --crate-type cdylib"

DRIVER_PATH="$(bash mssql-odbc/scripts/finalize-artifact.sh release)"
cp "$DRIVER_PATH" "$DROP_DIR/"
ls -la "$DROP_DIR"
