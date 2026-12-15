# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

from pathlib import Path
import os
import re
import shutil
import subprocess
import uuid

import pytest

ROOT = Path(__file__).parents[1]
POWERSHELL = shutil.which("pwsh") or shutil.which("powershell")
ODBC_LAB_SCRIPT = ROOT / "mssql-odbc-bench" / "perf-lab" / "run-benchmarks.ps1"
ON_WINDOWS = POWERSHELL is not None and os.name == "nt"


def powershell_functions(path, *names):
    lines = path.read_text(encoding="utf-8").splitlines()
    blocks = []
    for name in names:
        start = lines.index(f"function {name} {{")
        blocks.append("\n".join(lines[start : lines.index("}", start) + 1]))
    return "\n\n".join(blocks)


def run_powershell(command):
    result = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", command],
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stderr
    return result.stdout.splitlines()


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
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stderr
    assert f"RESULT:{expected}" in result.stdout


@pytest.mark.skipif(not ON_WINDOWS, reason="needs PowerShell and the Windows registry")
@pytest.mark.parametrize(
    ("harness_resolves", "expected"),
    [
        ("build", "ok"),
        ("build in other case", "ok"),
        ("stale build", "refused"),
        ("no alias", "refused"),
        ("deleted build", "refused"),
    ],
)
def test_driver_registration_is_checked_where_the_harness_resolves_it(
    tmp_path, harness_resolves, expected
):
    build = tmp_path / "candidate" / "mssqlodbc.dll"
    stale = tmp_path / "stale" / "mssqlodbc.dll"
    for dll, contents in ((build, b"candidate"), (stale, b"stale")):
        dll.parent.mkdir()
        dll.write_bytes(contents)
    resolved = {
        "build": f"'{build}'",
        "build in other case": f"'{str(build).upper()}'",
        "stale build": f"'{stale}'",
        "no alias": "$null",
        "deleted build": f"'{build}'",
    }[harness_resolves]
    delete = f"Remove-Item -LiteralPath '{build}'" if harness_resolves == "deleted build" else ""
    # The registration goes to a scratch HKCU key; what the x64 harness's Driver
    # Manager resolves is the stand-in below.
    root = f"HKCU:\\Software\\mssql-rs-tests\\{uuid.uuid4().hex}"
    functions = powershell_functions(
        ODBC_LAB_SCRIPT, "Set-DriverRegistration", "Assert-DriverRegistration"
    )
    stdout = run_powershell(
        f"""
$ErrorActionPreference = 'Stop'
$script:OdbcInstRoot = '{root}\\ODBCINST.INI'
$script:DriversRegKey = "$script:OdbcInstRoot\\ODBC Drivers"
New-Item -Path $script:OdbcInstRoot -Force | Out-Null
{functions}
function Get-OdbcDriverPath {{ param($Name) {resolved} }}
try {{
    Set-DriverRegistration -Name 'lab alias' -DriverPath '{build}' | Out-Null
    {delete}
    Assert-DriverRegistration -Name 'lab alias' -DriverPath '{build}'
    Write-Output 'RESULT:ok'
}} catch {{
    if ($_.Exception.Message -notlike "The lab alias 'lab alias' resolves to *") {{ throw }}
    Write-Output 'RESULT:refused'
}} finally {{
    Remove-Item -LiteralPath '{root}' -Recurse -Force
}}
"""
    )
    assert f"RESULT:{expected}" in stdout


@pytest.mark.skipif(not ON_WINDOWS, reason="needs PowerShell and the Windows registry")
def test_driver_registration_restore_preserves_existing_state_and_cleans_new_keys():
    root = f"HKCU:\\Software\\mssql-rs-tests\\{uuid.uuid4().hex}"
    functions = powershell_functions(
        ODBC_LAB_SCRIPT,
        "Get-RegistryValueState",
        "Save-DriverRegistration",
        "Set-DriverRegistration",
        "Open-WritableRegistryKey",
        "Restore-RegistryValue",
        "Remove-EmptyRegistryKey",
        "Restore-DriverRegistration",
    )
    stdout = run_powershell(
        f"""
$ErrorActionPreference = 'Stop'
{functions}
try {{
    $script:OdbcInstRoot = '{root}\\existing\\ODBCINST.INI'
    $script:DriversRegKey = "$script:OdbcInstRoot\\ODBC Drivers"
    New-Item -Path $script:OdbcInstRoot -Force | Out-Null
    New-Item -Path $script:DriversRegKey -Force | Out-Null
    $existingName = 'existing alias'
    $existingKey = "$script:OdbcInstRoot\\$existingName"
    New-Item -Path $existingKey | Out-Null
    Set-ItemProperty -LiteralPath $existingKey -Name 'Driver' -Value 'previous-driver'
    Set-ItemProperty -LiteralPath $existingKey -Name 'Custom' -Value 'keep-custom-value'
    Set-ItemProperty -LiteralPath $script:DriversRegKey -Name $existingName -Value 'Previous'
    Set-ItemProperty -LiteralPath $script:DriversRegKey -Name 'sibling alias' -Value 'Installed'

    $state = Save-DriverRegistration -Name $existingName
    Set-DriverRegistration -Name $existingName -DriverPath 'replacement-driver' | Out-Null
    Restore-DriverRegistration -State $state

    if (-not (Test-Path -LiteralPath $existingKey)) {{
        throw 'Restore removed a pre-existing driver key'
    }}
    if (-not (Test-Path -LiteralPath $script:DriversRegKey)) {{
        throw 'Restore removed the pre-existing ODBC Drivers key'
    }}
    if ((Get-ItemPropertyValue -LiteralPath $existingKey -Name 'Driver') -cne 'previous-driver') {{
        throw 'Restore did not restore the previous Driver value'
    }}
    if ((Get-ItemPropertyValue -LiteralPath $existingKey -Name 'Custom') -cne 'keep-custom-value') {{
        throw 'Restore changed a custom driver value'
    }}
    if ((Get-ItemProperty -LiteralPath $existingKey).PSObject.Properties['Setup']) {{
        throw 'Restore retained a Setup value that was absent before registration'
    }}
    if ((Get-ItemPropertyValue -LiteralPath $script:DriversRegKey -Name $existingName) -cne 'Previous') {{
        throw 'Restore did not restore the existing ODBC Drivers entry'
    }}
    if ((Get-ItemPropertyValue -LiteralPath $script:DriversRegKey -Name 'sibling alias') -cne 'Installed') {{
        throw 'Restore changed a sibling ODBC Drivers entry'
    }}

    $script:OdbcInstRoot = '{root}\\empty\\ODBCINST.INI'
    $script:DriversRegKey = "$script:OdbcInstRoot\\ODBC Drivers"
    $emptyName = 'empty alias'
    $emptyKey = "$script:OdbcInstRoot\\$emptyName"
    New-Item -Path $emptyKey -Force | Out-Null
    New-Item -Path $script:DriversRegKey | Out-Null
    $state = Save-DriverRegistration -Name $emptyName
    Set-DriverRegistration -Name $emptyName -DriverPath 'empty-driver' | Out-Null
    Restore-DriverRegistration -State $state

    if (-not (Test-Path -LiteralPath $emptyKey)) {{
        throw 'Restore removed a pre-existing empty driver key'
    }}
    if (-not (Test-Path -LiteralPath $script:DriversRegKey)) {{
        throw 'Restore removed a pre-existing empty ODBC Drivers key'
    }}
    if ((Get-Item -LiteralPath $emptyKey).ValueCount -ne 0) {{
        throw 'Restore left values in a previously empty driver key'
    }}
    if ((Get-Item -LiteralPath $script:DriversRegKey).ValueCount -ne 0) {{
        throw 'Restore left values in a previously empty ODBC Drivers key'
    }}

    $script:OdbcInstRoot = '{root}\\absent\\ODBCINST.INI'
    $script:DriversRegKey = "$script:OdbcInstRoot\\ODBC Drivers"
    New-Item -Path $script:OdbcInstRoot -Force | Out-Null
    $siblingKey = "$script:OdbcInstRoot\\sibling driver"
    New-Item -Path $siblingKey | Out-Null
    Set-ItemProperty -LiteralPath $siblingKey -Name 'Driver' -Value 'sibling-driver'
    $newName = 'new alias'
    $newKey = "$script:OdbcInstRoot\\$newName"
    $state = Save-DriverRegistration -Name $newName
    Set-DriverRegistration -Name $newName -DriverPath 'new-driver' | Out-Null
    Restore-DriverRegistration -State $state

    if (Test-Path -LiteralPath $newKey) {{
        throw 'Restore retained a newly created driver key'
    }}
    if (Test-Path -LiteralPath $script:DriversRegKey) {{
        throw 'Restore retained the newly created ODBC Drivers key'
    }}
    if (-not (Test-Path -LiteralPath $siblingKey)) {{
        throw 'Restore removed a sibling driver key'
    }}
    if ((Get-ItemPropertyValue -LiteralPath $siblingKey -Name 'Driver') -cne 'sibling-driver') {{
        throw 'Restore changed the sibling driver registration'
    }}
    Write-Output 'RESULT:ok'
}} finally {{
    Remove-Item -LiteralPath '{root}' -Recurse -Force
}}
"""
    )
    assert "RESULT:ok" in stdout


@pytest.mark.skipif(not ON_WINDOWS, reason="needs PowerShell and the Windows registry")
def test_driver_registration_restore_preserves_raw_values_and_kinds():
    root = f"HKCU:\\Software\\mssql-rs-tests\\{uuid.uuid4().hex}"
    functions = powershell_functions(
        ODBC_LAB_SCRIPT,
        "Get-RegistryValueState",
        "Save-DriverRegistration",
        "Set-DriverRegistration",
        "Open-WritableRegistryKey",
        "Restore-RegistryValue",
        "Remove-EmptyRegistryKey",
        "Restore-DriverRegistration",
    )
    stdout = run_powershell(
        f"""
$ErrorActionPreference = 'Stop'
{functions}
function Assert-RawValue($Path, $Name, $Kind, $Expected) {{
    $key = Get-Item -LiteralPath $Path
    try {{
        $actualKind = $key.GetValueKind($Name)
        $raw = $key.GetValue($Name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    }} finally {{
        $key.Dispose()
    }}
    if ($actualKind -ne $Kind) {{ throw "$Name restored as $actualKind, not $Kind" }}
    if (($raw -join '|') -cne ($Expected -join '|')) {{ throw "$Name restored as '$raw', not '$Expected'" }}
}}
try {{
    $script:OdbcInstRoot = '{root}\\ODBCINST.INI'
    $script:DriversRegKey = "$script:OdbcInstRoot\\ODBC Drivers"
    $name = 'typed alias'
    $key = "$script:OdbcInstRoot\\$name"
    New-Item -Path $key -Force | Out-Null
    New-Item -Path $script:DriversRegKey | Out-Null
    New-ItemProperty -LiteralPath $key -Name 'Driver' -PropertyType ExpandString -Value '%TEMP%\\driver.dll' | Out-Null
    New-ItemProperty -LiteralPath $key -Name 'Setup' -PropertyType MultiString -Value @('first', '%TEMP%') | Out-Null
    New-ItemProperty -LiteralPath $script:DriversRegKey -Name $name -PropertyType DWord -Value 7 | Out-Null

    $state = Save-DriverRegistration -Name $name
    Set-DriverRegistration -Name $name -DriverPath 'replacement-driver' | Out-Null
    Restore-DriverRegistration -State $state

    Assert-RawValue $key 'Driver' ExpandString '%TEMP%\\driver.dll'
    Assert-RawValue $key 'Setup' MultiString @('first', '%TEMP%')
    Assert-RawValue $script:DriversRegKey $name DWord 7
    Write-Output 'RESULT:ok'
}} finally {{
    Remove-Item -LiteralPath '{root}' -Recurse -Force
}}
"""
    )
    assert "RESULT:ok" in stdout


@pytest.mark.skipif(not ON_WINDOWS, reason="needs PowerShell and the Windows registry")
def test_odbc_driver_path_reads_the_driver_managers_registration():
    stdout = run_powershell(
        f"""
$ErrorActionPreference = 'Stop'
{powershell_functions(ODBC_LAB_SCRIPT, "Get-OdbcDriverPath")}
Write-Output "INBOX:$(Get-OdbcDriverPath -Name 'SQL Server')"
Write-Output "ABSENT:$(Get-OdbcDriverPath -Name 'mssql-rs absent {uuid.uuid4().hex}')"
"""
    )
    # Windows ships the legacy SQL Server ODBC driver in both registry views; the
    # helper must resolve the x64 System32 registration, not the SysWOW64 copy.
    assert any(
        line.startswith("INBOX:")
        and line.lower().endswith("\\system32\\sqlsrv32.dll")
        for line in stdout
    ), stdout
    assert "ABSENT:" in stdout


def test_odbc_driver_path_is_pinned_to_the_x64_registry_selector():
    function = powershell_functions(ODBC_LAB_SCRIPT, "Get-OdbcDriverPath")
    assert re.search(
        r"OpenBaseKey\(\s*"
        r"\[Microsoft\.Win32\.RegistryHive\]::LocalMachine,\s*"
        r"\[Microsoft\.Win32\.RegistryView\]::Registry64\s*\)",
        function,
    ), function
