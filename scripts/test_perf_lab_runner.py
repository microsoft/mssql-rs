# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

from pathlib import Path
import shutil
import subprocess

import pytest

ROOT = Path(__file__).parents[1]
POWERSHELL = shutil.which("pwsh") or shutil.which("powershell")


@pytest.mark.skipif(POWERSHELL is None, reason="PowerShell is unavailable")
@pytest.mark.parametrize(
    ("git", "winget", "choco", "expected"),
    [
        (True, False, False, "none"),
        (False, True, True, "winget"),
        (False, False, True, "choco"),
        (False, False, False, "missing-tools"),
    ],
)
def test_git_provisioning_requires_an_installed_package_manager(
    git, winget, choco, expected
):
    source = (ROOT / "mssql-tds-bench" / "perf-lab" / "run-benchmarks.ps1").read_text(
        encoding="utf-8"
    )
    block = source.split("# --- git (", 1)[1].split(
        "if (-not (Get-Command critcmp", 1
    )[0]
    block = "# --- git (" + block
    command = """
$ErrorActionPreference = 'Stop'
$script:installed = 'none'
$script:available = @{
    git = $GIT
    winget = $WINGET
    choco = $CHOCO
}
function Get-Command {
    param($Name, $ErrorAction)
    if ($script:available[$Name]) { return $Name }
}
function winget { $script:installed = 'winget'; $script:available.git = $true }
function choco { $script:installed = 'choco'; $script:available.git = $true }
function Set-ExecutionPolicy { throw 'execution-policy bypass attempted' }
function Invoke-Expression { throw 'downloaded code evaluation attempted' }
try {
    & {
$BLOCK
    }
} catch {
    if ($_.Exception.Message -notlike 'git is missing; provision Git*') { throw }
    $script:installed = 'missing-tools'
}
Write-Output "RESULT:$script:installed"
""".replace("$GIT", "$true" if git else "$false")
    command = command.replace("$WINGET", "$true" if winget else "$false")
    command = command.replace("$CHOCO", "$true" if choco else "$false")
    command = command.replace("$BLOCK", block)
    result = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", command],
        check=True,
        capture_output=True,
        text=True,
    )
    assert f"RESULT:{expected}" in result.stdout
