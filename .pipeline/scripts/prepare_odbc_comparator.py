# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Fetch the Python comparator at the benchmark harness's pinned revision."""

import os
from pathlib import Path
import re
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]
TOOLS = Path("tools", "compare.py")
CACHE = ROOT / "target" / "odbc-comparator-tests" / "googlebenchmark-src"


def comparator_path():
    if "GBENCH_COMPARE" in os.environ:
        return Path(os.environ["GBENCH_COMPARE"]).resolve()
    for source in (
        CACHE,
        ROOT / "target" / "odbc-bench" / "_deps" / "googlebenchmark-src",
        ROOT / "mssql-odbc-bench" / "build" / "_deps" / "googlebenchmark-src",
    ):
        if (source / TOOLS).is_file():
            return source / TOOLS
    return CACHE / TOOLS


def pinned_revision():
    manifest = (ROOT / "mssql-odbc-bench" / "CMakeLists.txt").read_text(encoding="utf-8")
    pin = re.search(r"FetchContent_Declare\(\s*googlebenchmark\b[^)]*?\bGIT_TAG\s+([a-f0-9]{40})\b", manifest)
    if not pin:
        raise ValueError("expected an immutable googlebenchmark GIT_TAG in mssql-odbc-bench/CMakeLists.txt")
    return pin[1]


def check_checkout(script, revision):
    if not script.is_file():
        raise FileNotFoundError(
            f"{script} not found. Run .pipeline/scripts/prepare_odbc_comparator.py "
            "with Python, or set GBENCH_COMPARE to the pinned checkout's tools/compare.py."
        )
    head = subprocess.check_output(
        ["git", "-C", script.parent, "rev-parse", "HEAD"], text=True
    ).strip()
    if head != revision:
        raise ValueError(f"{script}: expected Google Benchmark {revision}, found {head}")


def main():
    script = comparator_path()
    revision = pinned_revision()
    if "GBENCH_COMPARE" not in os.environ and not script.exists():
        CACHE.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=CACHE.parent) as tmp:
            checkout = Path(tmp) / "src"
            subprocess.run(["git", "init", "--quiet", checkout], check=True)
            git = ["git", "-C", checkout]
            subprocess.run([*git, "fetch", "--quiet", "--depth=1", "--no-tags",
                            "https://github.com/google/benchmark.git", revision], check=True)
            subprocess.run([*git, "checkout", "--quiet", "--detach", revision], check=True)
            checkout.rename(CACHE)
    check_checkout(script, revision)
    print(f"Google Benchmark {revision}: {script}")


if __name__ == "__main__":
    main()
