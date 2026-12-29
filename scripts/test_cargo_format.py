# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Exercise Cargo's formatting check against previously skipped Rust sources."""

import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

_ROOT = Path(__file__).resolve().parents[1]


class CargoFormatTests(unittest.TestCase):
    def test_cargo_fmt_rejects_drift_in_each_split_source(self):
        source = _ROOT / "mssql-tds" / "src" / "connection" / "tds_client"
        sqlcmd = _ROOT / "mssql-sqlcmd"
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory)
            target = fixture / "src" / "tds_client"
            shutil.copytree(source / "tests", target / "tests")
            shutil.copyfile(source / "tests.rs", target / "tests.rs")
            shutil.copyfile(sqlcmd / "build.rs", fixture / "build.rs")
            build_source = fixture / "i18n" / "build_i18n.rs"
            build_source.parent.mkdir()
            shutil.copyfile(sqlcmd / "i18n" / build_source.name, build_source)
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

            sections = sorted((target / "tests").rglob("*.rs"))
            self.assertTrue(sections, "no TDS client test sections copied")
            probes = {}
            for section in [*sections, build_source]:
                probes[section] = section.read_bytes() + b"\nfn fmt_probe( ){}\n"
                section.write_bytes(probes[section])

            dirty = check()
            self.assertEqual(dirty.returncode, 1, dirty.stdout + dirty.stderr)
            output = dirty.stdout.replace("\\", "/")
            for section, unformatted in probes.items():
                relative = section.relative_to(fixture).as_posix()
                with self.subTest(section=relative):
                    self.assertRegex(output, rf"(?m)^Diff in (?:.*/)?{re.escape(relative)}:\d+:")
                    self.assertEqual(section.read_bytes(), unformatted)


if __name__ == "__main__":
    unittest.main()
