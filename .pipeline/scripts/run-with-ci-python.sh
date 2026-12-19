#!/bin/bash
set -euo pipefail

# The shared Ubuntu 22.04 image has Python 3.10. Install the binding test
# interpreter inside the disposable container, without replacing system Python.
runtime=$(mktemp -d)
/usr/bin/python3 -m venv "$runtime/bootstrap"
"$runtime/bootstrap/bin/python" -m pip --disable-pip-version-check --quiet install 'uv==0.13.13'
uv="$runtime/bootstrap/bin/uv"
export UV_PYTHON_INSTALL_DIR="$runtime/python"
"$uv" --no-config python install --no-bin 3.11
python=$("$uv" --no-config python find --managed-python 3.11)
export PATH="${python%/*}:$PATH"

# Rust test binaries embed Python instead of starting the interpreter.
prefix=${python%/bin/*}
export LD_LIBRARY_PATH="$prefix/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

exec "$@"
