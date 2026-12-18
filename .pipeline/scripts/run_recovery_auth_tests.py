#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Run recovery-authentication tests or verify their results in a full Python run."""

import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import venv
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[2]
TESTS = [
    "mssql-py-core/tests/test_async_entra_id_token_factory.py",
    "mssql-py-core/tests/test_async_entra_id_connect.py",
    "mssql-py-core/tests/test_async_entra_builtin_credentials.py",
    "mssql-py-core/tests/test_async_entra_recovery.py",
]


def run(command, *, env=None, cwd=None):
    subprocess.run(command, cwd=cwd or ROOT, env=env, check=True)


def validate_junit(results):
    modules = {Path(test).stem for test in TESTS}
    seen = set()
    skipped = set()
    for case in ET.parse(results).iter("testcase"):
        matches = modules.intersection(case.get("classname", "").split("."))
        seen.update(matches)
        if case.find("skipped") is not None:
            skipped.update(matches)
    if seen != modules or skipped:
        raise RuntimeError(
            "Recovery-authentication tests must run without skips "
            f"(missing={sorted(modules - seen)}, skipped={sorted(skipped)})"
        )


def main():
    run_lifecycle = os.environ.get("RUN_PLATFORM_LIFECYCLE_TESTS") == "true"
    # Keep the SQL password out of the venv bootstrap, builds, and mock suite.
    sql_password = os.environ.pop("LIFECYCLE_SQL_PASSWORD", "")
    sql_server = os.environ.pop("LIFECYCLE_SQL_SERVER", "") or "localhost,1433"
    if run_lifecycle and not sql_password:
        raise RuntimeError("The live lifecycle suite requires LIFECYCLE_SQL_PASSWORD")

    with tempfile.TemporaryDirectory(prefix="recovery-auth-") as temp_dir:
        temp = Path(temp_dir)
        venv_dir = temp / "venv"
        venv.EnvBuilder(with_pip=True).create(venv_dir)
        python = venv_dir / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
        wheels = temp / "wheels"
        wheels.mkdir()

        run(
            [
                str(python),
                "-m",
                "pip",
                "install",
                "maturin>=1.0,<2.0",
                "pytest>=7.0",
                "pytest-asyncio>=0.21.0",
                "python-dotenv>=1.0.0",
                "azure-identity>=1.25.3",
                "aiohttp>=3.12",
            ]
        )

        env = os.environ.copy()
        env["PYO3_PYTHON"] = str(python)
        if sys.platform == "darwin":
            env.setdefault("MACOSX_DEPLOYMENT_TARGET", "10.15")
            env.setdefault(
                "OPENSSL_DIR",
                subprocess.check_output(["brew", "--prefix", "openssl@3"], text=True).strip(),
            )

        for manifest in ("mssql-py-core/Cargo.toml", "mssql-mock-tds-py/Cargo.toml"):
            command = [
                str(python),
                "-m",
                "maturin",
                "build",
                "--manifest-path",
                manifest,
                "--interpreter",
                str(python),
                "--out",
                str(wheels),
            ]
            if sys.platform == "linux":
                command.extend(["--auditwheel", "skip"])
            run(command, env=env)

        built_wheels = sorted(wheels.glob("*.whl"))
        if len(built_wheels) != 2:
            raise RuntimeError(f"Expected two freshly built extension wheels, found {len(built_wheels)}")
        run([str(python), "-m", "pip", "install", "--no-deps", *map(str, built_wheels)])

        results = ROOT / "mssql-py-core" / "target" / "recovery-auth-junit.xml"
        results.parent.mkdir(parents=True, exist_ok=True)
        run(
            [
                str(python),
                "-m",
                "pytest",
                *TESTS,
                "-q",
                "--tb=short",
                "-ra",
                f"--junitxml={results}",
            ],
            env=env,
        )

        validate_junit(results)

        if run_lifecycle:
            run(
                [str(python), "tests/run_platform_lifecycle_tests.py"],
                cwd=ROOT / "mssql-py-core",
                env={
                    **env,
                    "SQL_SERVER": sql_server,
                    "SQL_DATABASE": "master",
                    "DB_USERNAME": "sa",
                    "SQL_PASSWORD": sql_password,
                    "TRUST_SERVER_CERTIFICATE": "true",
                },
            )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verify-report", type=Path, help="Check an existing pytest JUnit report")
    args = parser.parse_args()
    if args.verify_report is None:
        main()
    else:
        validate_junit(args.verify_report)
