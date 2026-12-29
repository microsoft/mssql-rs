# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Exercise Cargo's formatting check against the TDS client test module tree."""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

_ROOT = Path(__file__).resolve().parents[1]


class CargoFormatTests(unittest.TestCase):
    def test_cargo_fmt_rejects_drift_in_split_tds_client_tests(self):
        source = _ROOT / "mssql-tds" / "src" / "connection" / "tds_client"
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory)
            target = fixture / "src" / "tds_client"
            shutil.copytree(source / "tests", target / "tests")
            shutil.copyfile(source / "tests.rs", target / "tests.rs")
            (target.parent / "lib.rs").write_text(
                '#[cfg(test)]\n#[path = "tds_client/tests.rs"]\nmod tests;\n',
                encoding="utf-8",
            )
            manifest = fixture / "Cargo.toml"
            manifest.write_text(
                '[package]\nname = "fmt-fixture"\nversion = "0.0.0"\nedition = "2024"\n',
                encoding="utf-8",
            )

            def check():
                return subprocess.run(
                    ["cargo", "fmt", "--manifest-path", str(manifest), "--", "--check"],
                    cwd=_ROOT,
                    capture_output=True,
                    encoding="utf-8",
                )

            clean = check()
            self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)

            section = target / "tests" / "transaction_response.rs"
            unformatted = section.read_bytes() + b"\nfn fmt_probe( ){}\n"
            section.write_bytes(unformatted)

            dirty = check()
            self.assertEqual(dirty.returncode, 1, dirty.stdout + dirty.stderr)
            self.assertRegex(dirty.stdout, r"(?m)^Diff in .*transaction_response\.rs:\d+:")
            self.assertEqual(section.read_bytes(), unformatted)


if __name__ == "__main__":
    unittest.main()
