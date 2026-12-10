#!/bin/bash
# Usage: containerized-pycore-rust-test.sh [--pool-key-only]
# PR runs execute the full suite with coverage, including the SQL-auth pool-key
# contracts. --pool-key-only runs just those contracts (non-PR builds).
set -e
source ~/.cargo/env

echo '==> Preparing Python consumers for embedded Python tests...'
python3 -m venv /tmp/pycore-rust-venv
export PYO3_PYTHON=/tmp/pycore-rust-venv/bin/python
# The pool-key contracts compare against the latest supported mssql-python parser.
"$PYO3_PYTHON" -m pip install --quiet --upgrade -r /workspace/mssql-py-core/tests/requirements-pool-key.txt

if [ "${1:-}" = "--pool-key-only" ]; then
  echo '==> Running SQL-auth pool-key contracts...'
  exec "$PYO3_PYTHON" /workspace/.pipeline/scripts/run-sql-pool-keys.py
fi

# Exercise the dev extra's minimum through the Rust importer, not the latest release.
"$PYO3_PYTHON" -m pip install --quiet 'pyarrow==21.0.0'
# Embedded PyO3 initializes the base interpreter, not the venv's package paths.
PYTHONPATH="$("$PYO3_PYTHON" -c 'import sysconfig; print(sysconfig.get_path("purelib"))')${PYTHONPATH:+:$PYTHONPATH}"
export PYTHONPATH

# mssql-py-core is excluded from the Cargo workspace, so its Rust unit tests
# need a dedicated run here.
echo '==> Running mssql-py-core Rust unit tests with coverage...'
cd /workspace/mssql-py-core
# Its dependencies are resolved apart from the workspace's, which the build
# fetched: without this, the --frozen runs fail on any crate the agent's cargo
# cache does not already hold.
cargo fetch
cargo llvm-cov clean --workspace
cargo llvm-cov nextest --frozen --profile ci --no-fail-fast --no-report

echo '==> Running live SQL pool tests...'
cargo llvm-cov nextest --frozen --test pool_sql -E 'test(live_)' \
  --run-ignored only --profile pool-sql --no-fail-fast --no-report

echo '==> Running SQL-auth pool-key contracts with coverage...'
"$PYO3_PYTHON" /workspace/.pipeline/scripts/run-sql-pool-keys.py --llvm-cov --parser-only

echo '==> Generating mssql-py-core Rust coverage report...'
# Scope to mssql-py-core's own sources: the mssql-tds path dependency is covered
# comprehensively by the mssql-tds suite and would otherwise leak into this report.
mkdir -p /workspace/target
cargo llvm-cov report --ignore-filename-regex '(^|/)mssql-tds/' \
  --cobertura --output-path /workspace/target/pycore-rust-cobertura.xml
