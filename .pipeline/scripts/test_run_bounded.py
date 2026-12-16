# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Unit tests for .pipeline/scripts/run-bounded.sh timing overrides.

Runs under `python3 -m unittest discover -s .pipeline/scripts -p 'test_*.py' -v`
in Build_Linux using Python stdlib only.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "run-bounded.sh"
BASH = shutil.which("bash")


def _require_bash(test: unittest.TestCase) -> str:
    if BASH is None:
        if sys.platform.startswith("linux"):
            test.fail("Bash is required on Linux CI to verify run-bounded.sh")
        test.skipTest("Bash is required")
    return BASH


class RunBoundedOverrideTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="run-bounded-test-")
        self.root = Path(self._tmp.name)
        shutil.copyfile(SCRIPT, self.root / "run-bounded.sh")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _run(
        self, command: str, *, extra_env: dict[str, str] | None = None, timeout: int = 20
    ) -> subprocess.CompletedProcess[str]:
        bash = _require_bash(self)
        env = dict(os.environ)
        env.pop("RUN_BOUNDED_POLL_SECONDS", None)
        env.pop("RUN_BOUNDED_KILL_GRACE_SECONDS", None)
        if extra_env is not None:
            env.update(extra_env)
        return subprocess.run(
            [bash, "-c", command],
            cwd=self.root,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )

    def test_script_has_lf_line_endings(self) -> None:
        raw = SCRIPT.read_bytes()
        self.assertNotIn(b"\r", raw)
        self.assertTrue(raw.startswith(b"#!/bin/bash\n"))

    def test_unset_overrides_preserve_default_poll_and_kill_grace_values(self) -> None:
        res = self._run(
            """
set -euo pipefail
. ./run-bounded.sh
echo 100 > clock
date() { cat clock; }
sleep() {
  printf '%s\\n' "$1" >> sleeps
  if [ "$1" = "2" ]; then
    echo 200 > clock
  else
    command sleep 0.05
  fi
}
if run_bounded 60 bash -c 'command sleep 30'; then exit 1; else rc=$?; fi
exit "$rc"
"""
        )
        self.assertEqual(res.returncode, 124, res.stdout + res.stderr)
        sleeps = (self.root / "sleeps").read_text(encoding="utf-8").splitlines()
        self.assertEqual(sleeps, ["2", "5"])

    def test_valid_overrides_drive_poll_and_kill_grace_sleeps(self) -> None:
        res = self._run(
            """
set -euo pipefail
. ./run-bounded.sh
echo 100 > clock
date() { cat clock; }
sleep() {
  printf '%s\\n' "$1" >> sleeps
  if [ "$1" = "0.05" ]; then
    echo 200 > clock
  else
    command sleep 0.05
  fi
}
if run_bounded 60 bash -c 'command sleep 30'; then exit 1; else rc=$?; fi
exit "$rc"
""",
            extra_env={
                "RUN_BOUNDED_POLL_SECONDS": "0.05",
                "RUN_BOUNDED_KILL_GRACE_SECONDS": "0.2",
            },
        )
        self.assertEqual(res.returncode, 124, res.stdout + res.stderr)
        sleeps = (self.root / "sleeps").read_text(encoding="utf-8").splitlines()
        self.assertEqual(sleeps, ["0.05", "0.2"])

    def test_fast_overrides_complete_well_under_production_sleep_floors(self) -> None:
        # Without overrides, 5 fast commands cost >= 10s (5 x 2s poll) and 1 timeout
        # costs >= 6s (1s limit + 5s kill grace). With overrides, all 6 finish in ~2s.
        started = time.monotonic()
        res = self._run(
            """
set -euo pipefail
. ./run-bounded.sh
for i in 1 2 3 4 5; do
  run_bounded 10 bash -c 'sleep 0.02'
done
if run_bounded 1 bash -c 'trap "" TERM; sleep 20'; then
  exit 99
else
  rc=$?
fi
exit "$rc"
""",
            extra_env={
                "RUN_BOUNDED_POLL_SECONDS": "0.05",
                "RUN_BOUNDED_KILL_GRACE_SECONDS": "0.1",
            },
            timeout=15,
        )
        elapsed = time.monotonic() - started
        self.assertEqual(res.returncode, 124, res.stdout + res.stderr)
        self.assertLess(elapsed, 5.0, f"Expected fast overrides to finish <5s, took {elapsed:.2f}s")

    def test_invalid_overrides_fail_closed_without_running_child_or_clobbering_traps(self) -> None:
        bad_values = (
            "",
            "0",
            "0.0",
            "0.00",
            "02",
            "00.5",
            "-1",
            ".5",
            "1.",
            "abc",
            "1s",
            "1 2",
            "0.1\n2",
        )
        for var in ("RUN_BOUNDED_POLL_SECONDS", "RUN_BOUNDED_KILL_GRACE_SECONDS"):
            for value in bad_values:
                with self.subTest(var=var, value=value):
                    marker = self.root / "ran"
                    marker.unlink(missing_ok=True)
                    res = self._run(
                        """
set -euo pipefail
. ./run-bounded.sh
trap 'echo prior-term' TERM
trap 'echo prior-int' INT
trap 'echo prior-hup' HUP
if run_bounded 10 touch ran; then
  exit 99
else
  rc=$?
fi
printf 'TRAPS:%s|%s|%s\\n' "$(trap -p TERM)" "$(trap -p INT)" "$(trap -p HUP)"
exit "$rc"
""",
                        extra_env={var: value},
                    )
                    self.assertEqual(res.returncode, 2, (var, value, res.stdout, res.stderr))
                    self.assertIn(f"##[error]{var} must be a positive number of seconds", res.stderr)
                    self.assertFalse(marker.exists(), "Child command must not run on invalid override")
                    self.assertIn("prior-term", res.stdout)
                    self.assertIn("prior-int", res.stdout)
                    self.assertIn("prior-hup", res.stdout)


if __name__ == "__main__":
    unittest.main()
