#!/bin/bash
set -e
source ~/.cargo/env

echo '==> Checking format...'
./scripts/bfmt.sh
python3 scripts/test_cargo_format.py
