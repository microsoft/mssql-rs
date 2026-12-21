#!/bin/bash
set -e

# Update CA certificates in container
update-ca-certificates

# Source cargo environment
source ~/.cargo/env

# Run Python tests using the dev script
# Pass through any arguments (e.g., --skip-integration)
echo "Running Python tests for mssql-py-core..."
cd /workspace

bash .pipeline/scripts/ensure-rust-toolchain.sh /workspace

PYCORE_TEST_VENV_DIR=/tmp/pycore-python-venv ./dev/test-python.sh "$@"

if [[ "${REQUIRE_PYTHON_RECOVERY_AUTH:-}" == true ]]; then
    python3 .pipeline/scripts/run_recovery_auth_tests.py \
        --verify-report mssql-py-core/pytest-results.xml
fi

echo "Python tests completed successfully"
