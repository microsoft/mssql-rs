# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Tests that best-effort diagnostics in Generate-SqlCertificates.ps1 cannot fail the step.

PowerShell@2 ends a filePath script with `exit $LASTEXITCODE`, so a failed native
probe left as the last native call fails an otherwise successful SQL setup.

Runs under `python3 -m unittest discover -s .pipeline/scripts -p 'test_*.py' -v`.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "Generate-SqlCertificates.ps1"
NATIVE_CALL = re.compile(r"&\s*[\w.-]+\.exe\b", re.IGNORECASE)
RESET = re.compile(r"finally\s*\{[^}]*\$global:LASTEXITCODE\s*=\s*0", re.IGNORECASE)


def _functions(text: str) -> dict[str, str]:
    starts = [(m.start(), m.group(1)) for m in re.finditer(r"^function\s+([\w-]+)", text, re.MULTILINE)]
    bounds = starts + [(len(text), "")]
    return {name: text[start : bounds[i + 1][0]] for i, (start, name) in enumerate(starts)}


def _powershell() -> str | None:
    windows = Path(os.environ.get("WINDIR", r"C:\Windows")) / "System32/WindowsPowerShell/v1.0/powershell.exe"
    if windows.exists():
        return str(windows)
    return shutil.which("pwsh")


# The wrapper mirrors the PowerShell@2 filePath epilogue.
PROBE = r"""
$ast = [System.Management.Automation.Language.Parser]::ParseFile('{script}', [ref]$null, [ref]$null)
$ast.FindAll({{ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -in 'Get-DiskSectorReport', 'Invoke-SqlStartupDiagnostics' }}, $true) |
    ForEach-Object {{ . ([scriptblock]::Create($_.Extent.Text)) }}
function Get-SqlInstanceIds {{ @{{ MSSQLSERVER = 'MSSQL17.MSSQLSERVER' }} }}
function Get-SqlServiceName($n) {{ $n }}
function Get-SqlStartupParameters($id) {{ @{{ d = 'C:\data\master.mdf' }} }}
function Save-SqlDiagnostic($dir, $name, $block) {{ try {{ & $block | Out-Null }} catch {{ }} }}
function Get-CimInstance {{ [pscustomobject]@{{ Name = 'stub'; LastBootUpTime = Get-Date }} }}
function Get-WinEvent {{ }}
function Write-SqlKeyDiagnostics {{ }}
function fsutil.exe {{ $global:calls += 'fsutil.exe'; $global:LASTEXITCODE = 5; 'Error 5: Access is denied.' }}
function sc.exe {{ $global:calls += 'sc.exe'; $global:LASTEXITCODE = 1060 }}
function netstat.exe {{ $global:calls += 'netstat.exe'; $global:LASTEXITCODE = 1 }}
$env:BUILD_ARTIFACTSTAGINGDIRECTORY = '{staging}'
$global:calls = @()
{call} | Out-Null
Write-Host "calls: $($global:calls -join ',')"
if (!(Test-Path -LiteralPath variable:\LASTEXITCODE)) {{ exit 0 }}
exit $LASTEXITCODE
"""


class BestEffortDiagnosticsExitCodeTests(unittest.TestCase):
    def test_every_native_calling_function_resets_last_exit_code(self) -> None:
        functions = _functions(SCRIPT.read_text(encoding="utf-8"))
        native = {name: body for name, body in functions.items() if NATIVE_CALL.search(body)}
        self.assertIn("Get-DiskSectorReport", native)
        self.assertIn("Invoke-SqlStartupDiagnostics", native)
        for name, body in native.items():
            with self.subTest(function=name):
                self.assertRegex(body, RESET)

    def test_failed_probes_do_not_fail_the_step(self) -> None:
        shell = _powershell()
        if shell is None:
            self.skipTest("PowerShell is required")
        for call, probes in (
            ("Get-DiskSectorReport", ["fsutil.exe"]),
            ("Invoke-SqlStartupDiagnostics 'test'", ["sc.exe", "fsutil.exe", "netstat.exe"]),
        ):
            with self.subTest(call=call), tempfile.TemporaryDirectory() as staging:
                probe = Path(staging) / "probe.ps1"
                probe.write_text(
                    PROBE.format(script=SCRIPT, staging=staging, call=call),
                    encoding="utf-8",
                )
                result = subprocess.run(
                    [shell, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", str(probe)],
                    capture_output=True,
                    text=True,
                    timeout=120,
                )
                for native in probes:
                    self.assertIn(native, result.stdout)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
