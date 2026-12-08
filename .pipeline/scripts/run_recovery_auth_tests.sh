#!/bin/bash
set -euo pipefail
source ~/.cargo/env

python="${RECOVERY_AUTH_PYTHON:?Python 3.13 path must be provided}"
"$python" /workspace/.pipeline/scripts/run_recovery_auth_tests.py
