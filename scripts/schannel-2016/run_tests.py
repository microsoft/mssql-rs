# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Require a real build-14393 client before exercising Schannel."""

import os
import sys
from pathlib import Path

import pytest


def main():
    version = sys.getwindowsversion()
    print(f"Windows client: {version.major}.{version.minor}.{version.build}", flush=True)
    if (version.major, version.minor, version.build) != (10, 0, 14393):
        raise RuntimeError("This reproduction requires Windows Server 2016 build 14393")
    for name in ("SQL_SERVER", "SQL_PASSWORD"):
        if not os.environ.get(name):
            raise RuntimeError(f"{name} must be supplied at container runtime")

    harness = Path(__file__).parent
    os.chdir(harness / "results")

    import mssql_py_core
    import pyarrow

    print(f"Native extension: {mssql_py_core.__file__}", flush=True)
    print(f"PyArrow: {pyarrow.__version__}", flush=True)
    os.environ["MSSQL_BULKCOPY_TLS_REQUIRE_MODES"] = "1"
    return pytest.main(
        [
            str(harness / "test_bulkcopy_tls.py"),
            "-q",
            "-rA",
            "--tb=short",
            "--junitxml=schannel-2016.xml",
        ]
    )


if __name__ == "__main__":
    sys.exit(main())
