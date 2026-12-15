# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

import unittest

from update_requirements import _validate_environment


class ValidateEnvironmentTests(unittest.TestCase):
    def test_rejects_non_cpython_implementation(self):
        with self.assertRaisesRegex(RuntimeError, "64-bit CPython 3.10 on Windows x64"):
            _validate_environment("pypy", (3, 10), "nt", 2**63, "AMD64")

    def test_rejects_non_amd64_machine(self):
        with self.assertRaisesRegex(RuntimeError, "64-bit CPython 3.10 on Windows x64"):
            _validate_environment("cpython", (3, 10), "nt", 2**63, "ARM64")

    def test_accepts_64_bit_cpython_310_on_windows_amd64(self):
        _validate_environment("cpython", (3, 10), "nt", 2**63, "AMD64")


if __name__ == "__main__":
    unittest.main()
