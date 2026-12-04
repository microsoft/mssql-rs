# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Run native key contracts against the active Python consumer installation."""

import argparse
import importlib.metadata
import os
from pathlib import Path
import subprocess
import sys
import sysconfig

ROOT = Path(__file__).resolve().parents[2]
TEST_FILTER = (
    "(test(connection_key::) | test(connection::tests::) | "
    "test(async_connection::tests::) | test(odbc_auth::)) "
    "& not test(emit_process_key_digest)"
)
PARSER_FILTER = "test(connection_key::tests::python_parser_builds_compatible_keys)"


def main(argv=()):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--llvm-cov",
        action="store_true",
        help="run under cargo llvm-cov to reuse an instrumented build and add coverage",
    )
    parser.add_argument(
        "--parser-only",
        action="store_true",
        help="run only the ignored consumer-parser contract",
    )
    args = parser.parse_args(argv)

    import mssql_python

    print(
        "Testing real mssql-python parser:",
        importlib.metadata.version("mssql-python"),
        flush=True,
    )
    env = os.environ.copy()
    env["PYO3_PYTHON"] = sys.executable
    if sys.platform == "linux":
        libdir = sysconfig.get_config_var("LIBDIR")
        if not libdir:
            raise RuntimeError("The active Python interpreter does not define LIBDIR")
        env["LD_LIBRARY_PATH"] = os.pathsep.join(
            [libdir] + ([env["LD_LIBRARY_PATH"]] if env.get("LD_LIBRARY_PATH") else [])
        )
    elif sys.platform == "darwin":
        env["MACOSX_DEPLOYMENT_TARGET"] = env.get("MACOSX_DEPLOYMENT_TARGET") or "10.15"
    # Standalone PyO3 test binaries otherwise initialize the base interpreter,
    # not necessarily the venv/site-packages used by the invoking Python.
    env["PYTHONPATH"] = os.pathsep.join(
        [str(Path(mssql_python.__file__).resolve().parents[1])]
        + [entry for entry in sys.path if entry]
    )
    manifest = ROOT / "mssql-py-core" / "Cargo.toml"
    if not manifest.with_name("Cargo.lock").exists():
        subprocess.run(
            ["cargo", "generate-lockfile", "--manifest-path", str(manifest)],
            cwd=ROOT,
            env=env,
            check=True,
        )
    subprocess.run(
        ["cargo", "fetch", "--locked", "--manifest-path", str(manifest)],
        cwd=ROOT,
        env=env,
        check=True,
    )
    nextest = (
        ["cargo", "llvm-cov", "nextest", "--no-report"]
        if args.llvm_cov
        else ["cargo", "nextest", "run"]
    )
    subprocess.run(
        [
            *nextest,
            "--manifest-path",
            str(manifest),
            "--frozen",
            "--lib",
            "--profile",
            "pool-key",
            "--run-ignored",
            "only" if args.parser_only else "all",
            "-E",
            PARSER_FILTER if args.parser_only else TEST_FILTER,
            "--no-fail-fast",
        ],
        cwd=ROOT,
        env=env,
        check=True,
    )


if __name__ == "__main__":
    main(sys.argv[1:])
