# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Regenerate the Windows CPython 3.10 hash lock from requirements.in."""

import hashlib
import os
import platform
import re
import subprocess
import sys
import tempfile
import zipfile
from email.parser import Parser
from pathlib import Path


HERE = Path(__file__).resolve().parent
PIP_VERSION = "23.0.1"


def _validate_environment(implementation, version, os_name, maxsize, machine):
    if (
        implementation != "cpython"
        or version[:2] != (3, 10)
        or os_name != "nt"
        or maxsize <= 2**32
        or machine.lower() not in ("amd64", "x86_64")
    ):
        raise RuntimeError("Run with 64-bit CPython 3.10 on Windows x64")


def main():
    _validate_environment(
        sys.implementation.name,
        sys.version_info,
        os.name,
        sys.maxsize,
        platform.machine(),
    )
    pip_version = subprocess.check_output(
        [sys.executable, "-m", "pip", "--version"], text=True
    ).split()[1]
    if pip_version != PIP_VERSION:
        raise RuntimeError(f"Expected pip {PIP_VERSION}, found {pip_version}")

    with tempfile.TemporaryDirectory(prefix="schannel-requirements-") as directory:
        subprocess.run(
            [
                sys.executable,
                "-m",
                "pip",
                "download",
                "--only-binary=:all:",
                "--platform",
                "win_amd64",
                "--python-version",
                "3.10",
                "--implementation",
                "cp",
                "--abi",
                "cp310",
                "--dest",
                directory,
                "-r",
                str(HERE / "requirements.in"),
            ],
            check=True,
        )
        entries = []
        for wheel in sorted(Path(directory).glob("*.whl")):
            with zipfile.ZipFile(wheel) as archive:
                metadata_path = next(
                    name for name in archive.namelist() if name.endswith(".dist-info/METADATA")
                )
                metadata = Parser().parsestr(archive.read(metadata_path).decode("utf-8"))
            name = re.sub(r"[-_.]+", "-", metadata["Name"]).lower()
            version = metadata["Version"]
            digest = hashlib.sha256(wheel.read_bytes()).hexdigest()
            entries.append((name, version, digest))

    if not entries:
        raise RuntimeError("pip download produced no wheel files")
    lines = [
        f"# Generated with CPython 3.10, pip {PIP_VERSION}.",
        "# Regenerate from the repository root with:",
        "# python scripts/schannel-2016/update_requirements.py",
        "# Target: win_amd64, CPython 3.10, ABI cp310; hashes cover compatible wheels.",
    ]
    for name, version, digest in sorted(entries):
        lines.extend(["", f"{name}=={version} \\", f"    --hash=sha256:{digest}"])
    (HERE / "requirements-harness.txt").write_text(
        "\n".join(lines) + "\n", encoding="utf-8", newline="\n"
    )


if __name__ == "__main__":
    main()
