#!/bin/bash
set -euo pipefail
source ~/.cargo/env

# The Azure Linux host's cached Python requires a newer glibc than this image.
python3 -m venv /tmp/recovery-auth-bootstrap
/tmp/recovery-auth-bootstrap/bin/python -m pip install --quiet uv==0.8.22
exec /tmp/recovery-auth-bootstrap/bin/uv run --no-project --no-config \
  --managed-python --python 3.13 -- python /workspace/.pipeline/scripts/run_recovery_auth_tests.py
