# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

from pathlib import Path
import json
import os
import re
import shutil
import subprocess
import sys
import uuid

import pytest

ROOT = Path(__file__).parents[1]
POWERSHELL = shutil.which("pwsh") or shutil.which("powershell")
BASH = shutil.which("bash")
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


# The current mssql-odbc and mssql-mock-tds request an mssql-tds feature the baseline
# commit lacks, so the baseline build resolves only if the runner isolates the workspace.
FEATURE = 'features = ["azure-authentication"]'
SIBLING_DEPENDENCIES = {
    "mssql-mock-tds": f'mssql-tds = {{ path = "../mssql-tds", version = "0.6.0", {FEATURE} }}',
    "mssql-odbc": f'mssql-tds = {{ path = "../mssql-tds", {FEATURE} }}',
    "mssql-tds-bench": 'mssql-tds = { path = "../mssql-tds" }',
}
WORKSPACE = """[workspace]
resolver = "2"
{members}

[workspace.lints.rust]
unsafe_code = "forbid"

[profile.release]
opt-level = 0
"""
MULTI_LINE_MEMBERS = """members = [
    "mssql-tds", "mssql-tds-bench", "mssql-mock-tds", "mssql-odbc",
]"""
SINGLE_LINE_MEMBERS = (
    'members = ["mssql-tds", "mssql-tds-bench", "mssql-mock-tds", "mssql-odbc"]'
)
TDS_MANIFEST = """[package]
name = "mssql-tds"
version = "{version}"
edition = "2021"

[lib]
bench = false

[features]
test-util = []
{feature}

[lints]
workspace = true

[dev-dependencies]
mssql-mock-tds = {{ path = "../mssql-mock-tds" }}
"""
MARKER = 'pub fn marker() -> &\'static str {{ "{}" }}'
STALE_SENTINEL = ".mssql-tds-candidate/sentinel"
RESTORED_FILES = ["Cargo.toml", "mssql-tds/Cargo.toml", "mssql-tds/src/lib.rs"]
EXPECTED_ERRORS = {
    "candidate": "candidate bench compilation failed",
    "baseline": "baseline bench compilation failed",
    "missing-members": "expected one [workspace] members array",
    "stale-source": "an earlier run did not finish restoring",
}


def _write(root, path, text):
    target = root / path
    target.parent.mkdir(parents=True, exist_ok=True)
    # LF only: some Bash builds reject CRLF scripts, and Cargo manifests stay byte-stable.
    target.write_text(text, encoding="utf-8", newline="\n")


def _git(root, *args):
    return subprocess.run(
        ["git", *args], cwd=root, check=True, capture_output=True, text=True
    ).stdout.strip()


def _write_tds(root, side, case):
    feature = "azure-authentication = []" if side == "candidate" else ""
    source = "invalid Rust" if case == side else MARKER.format(side)
    version = "0.6.0" if side == "candidate" else "0.4.0"
    _write(root, "mssql-tds/Cargo.toml", TDS_MANIFEST.format(version=version, feature=feature))
    _write(root, "mssql-tds/src/lib.rs", source)


def _write_siblings(root):
    for name, dependency in SIBLING_DEPENDENCIES.items():
        manifest = f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n'
        manifest += f"\n[lib]\nbench = false\n\n[dependencies]\n{dependency}\n"
        _write(root, f"{name}/Cargo.toml", manifest)
        _write(root, f"{name}/src/lib.rs", "")
    with (root / "mssql-tds-bench/Cargo.toml").open("a") as manifest:
        manifest.write('\n[[bench]]\nname = "probe"\nharness = false\n')
    _write(
        root,
        "mssql-tds-bench/benches/probe.rs",
        'fn main() { println!("{}", mssql_tds::marker()); }',
    )


def _make_fixture(root, case):
    """Commits the baseline mssql-tds, then writes the candidate. Returns the baseline SHA."""
    members = SINGLE_LINE_MEMBERS if case == "single-line-members" else MULTI_LINE_MEMBERS
    if case == "missing-members":
        members = members.replace("members", "default-members")
    _write(root, "Cargo.toml", WORKSPACE.format(members=members))
    _write_siblings(root)
    _write_tds(root, "baseline", case)
    _git(root, "init", "--quiet")
    _git(root, "add", ".")
    _git(
        root,
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "-m",
        "baseline",
    )
    _write_tds(root, "candidate", case)
    if case == "stale-source":
        _write(root, STALE_SENTINEL, "do not replace")
    return _git(root, "rev-parse", "HEAD")


def _section(source, start, end):
    return source[source.index(start) : source.index(end)]


def _runner_command(runner, executable, root, baseline):
    """Writes the runner's build section, with a warm-up that records the workspace it
    saw, to a script file and returns the command that runs it."""
    extension = "sh" if runner == "bash" else "ps1"
    source = (ROOT / "mssql-tds-bench/perf-lab" / f"run-benchmarks.{extension}").read_text(
        encoding="utf-8"
    )
    if runner == "bash":
        block = _section(source, "# --- Build both sides,", 'echo ">>> Interleaving')
        # Git Bash may resolve python3 to the Windows Store alias.
        script = f"""set -euo pipefail
python3() {{ "{Path(sys.executable).as_posix()}" "$@"; }}
REPO_ROOT="$(pwd)"
BASELINE_COMMIT={baseline}
warmup_pass() {{
    cp Cargo.toml warmup-Cargo.toml
    cargo metadata --format-version 1 --offline > warmup-metadata.json
}}
{block}
printf '%s\\n' "$CAND_BINS" > candidate-bins.txt
printf '%s\\n' "$BASE_BINS" > baseline-bins.txt
"""
        _write(root, "runner.sh", script)
        return [executable, "runner.sh"]
    native = _section(source, "function Invoke-Native", "# Read an integer")
    block = _section(source, "# --- Build both sides,", "Write-Host '>>> Interleaving")
    # The catch prints the raw message: PowerShell 7's rendered errors add ANSI colours
    # and wrap long lines, which would split the phrase the test asserts on.
    script = f"""$ErrorActionPreference = 'Stop'
{native}
$RepoRoot = (Get-Location).Path
$BaselineCommit = '{baseline}'
function Invoke-WarmupPass {{
    Copy-Item Cargo.toml warmup-Cargo.toml
    Invoke-Native {{ cargo metadata --format-version 1 --offline }} | Set-Content warmup-metadata.json -Encoding utf8
}}
try {{
{block}
}} catch {{
    Write-Output "RUNNER ERROR: $($_.Exception.Message)"
    exit 1
}}
foreach ($side in 'candidate', 'baseline') {{
    $bins = if ($side -eq 'candidate') {{ $script:CandBins }} else {{ $script:BaseBins }}
    $bins.GetEnumerator() | ForEach-Object {{ "$($_.Key)`t$($_.Value)" }} |
        Set-Content "$side-bins.txt" -Encoding utf8
}}
"""
    _write(root, "runner.ps1", script)
    return [executable, "-NoProfile", "-NonInteractive", "-File", "runner.ps1"]


def _bench_binary(root, side):
    (entry,) = (root / f"{side}-bins.txt").read_text(encoding="utf-8-sig").splitlines()
    name, binary = entry.split("\t")
    assert name == "probe"
    return binary


def _assert_isolated_build(root):
    metadata = json.loads((root / "warmup-metadata.json").read_text(encoding="utf-8-sig"))
    assert sorted(p["name"] for p in metadata["packages"]) == ["mssql-tds", "mssql-tds-bench"]
    manifest = (root / "warmup-Cargo.toml").read_text(encoding="utf-8")
    assert '[workspace.lints.rust]\nunsafe_code = "forbid"' in manifest
    assert "[profile.release]\nopt-level = 0" in manifest
    for side in ("candidate", "baseline"):
        probe = subprocess.run(
            [_bench_binary(root, side)], check=True, capture_output=True, text=True
        )
        assert probe.stdout.strip() == side


@pytest.mark.skipif(shutil.which("cargo") is None, reason="Cargo is unavailable")
@pytest.mark.parametrize("runner", ["bash", "pwsh", "powershell"])
@pytest.mark.parametrize("case", [None, "single-line-members", *EXPECTED_ERRORS])
def test_bench_builds_isolate_workspace_and_restore_inputs(tmp_path, runner, case):
    executable = BASH if runner == "bash" else shutil.which(runner)
    if executable is None:
        pytest.skip(f"{runner} is unavailable")
    baseline = _make_fixture(tmp_path, case)
    preserved = RESTORED_FILES + ([STALE_SENTINEL] if case == "stale-source" else [])
    original = {path: (tmp_path / path).read_bytes() for path in preserved}
    env = {**os.environ, "CARGO_NET_OFFLINE": "true"}
    env.pop("CARGO_TARGET_DIR", None)

    result = subprocess.run(
        _runner_command(runner, executable, tmp_path, baseline),
        cwd=tmp_path,
        env=env,
        capture_output=True,
        text=True,
    )

    output = result.stdout + result.stderr
    if case in EXPECTED_ERRORS:
        assert result.returncode != 0, output
        assert EXPECTED_ERRORS[case] in output
    else:
        assert result.returncode == 0, output
        _assert_isolated_build(tmp_path)
    for path, content in original.items():
        assert (tmp_path / path).read_bytes() == content
    assert (tmp_path / ".mssql-tds-candidate").exists() == (case == "stale-source")
    assert _git(tmp_path, "worktree", "list", "--porcelain").count("worktree ") == 1

@pytest.mark.skipif(BASH is None, reason="Bash is unavailable")
def test_failed_manifest_restore_keeps_the_backup(tmp_path):
    source = (ROOT / "mssql-tds-bench/perf-lab/run-benchmarks.sh").read_text(encoding="utf-8")
    functions = _section(source, "# Byte-exact copies", "isolate_bench_workspace() {")
    _write(tmp_path, "Cargo.toml", "original workspace\n")
    _write(tmp_path, "mssql-tds/Cargo.toml", "original tds\n")
    # Removing mssql-tds/ after the backup makes the second restore copy fail. The EXIT
    # trap runs the restore under `|| true`, which disables `set -e` inside it.
    script = f"""set -euo pipefail
REPO_ROOT="$(pwd)"
{functions}
backup_bench_manifests
rm -rf mssql-tds
restore_bench_manifests || true
cat "$MANIFEST_BACKUP/workspace.toml" "$MANIFEST_BACKUP/mssql-tds.toml"
"""
    _write(tmp_path, "restore.sh", script)
    assert b"\r" not in (tmp_path / "restore.sh").read_bytes()
    result = subprocess.run(
        [BASH, "restore.sh"], cwd=tmp_path, capture_output=True, text=True
    )
    assert result.returncode == 0, result.stderr
    assert "could not restore the perf manifests" in result.stderr
    assert result.stdout == "original workspace\noriginal tds\n"
@pytest.mark.skipif(POWERSHELL is None, reason="PowerShell is unavailable")
def test_failed_powershell_manifest_restore_keeps_the_backup(tmp_path):
    functions = powershell_functions(
        ROOT / "mssql-tds-bench/perf-lab/run-benchmarks.ps1",
        "Backup-BenchManifests",
        "Restore-BenchManifests",
    )
    _write(tmp_path, "Cargo.toml", "original workspace\n")
    _write(tmp_path, "mssql-tds/Cargo.toml", "original tds\n")
    # After the backup, point the workspace manifest into a missing directory so its
    # restore fails, and edit the mssql-tds manifest so its restore is observable.
    stdout = run_powershell(
        f"""
$ErrorActionPreference = 'Stop'
$WorkspaceManifest = '{tmp_path / "Cargo.toml"}'
$TdsManifest = '{tmp_path / "mssql-tds" / "Cargo.toml"}'
{functions}
$backup = Backup-BenchManifests
Set-Content -LiteralPath $TdsManifest -Value 'edited' -NoNewline
$WorkspaceManifest = '{tmp_path / "missing" / "Cargo.toml"}'
try {{ Restore-BenchManifests $backup; Write-Output 'RESULT:restored' }}
catch {{ Write-Output "ERROR:$($_.Exception.Message)" }}
Write-Output "TDS:$([System.IO.File]::ReadAllText($TdsManifest))"
Write-Output "BACKUP:$([System.IO.File]::ReadAllText((Join-Path $backup 'workspace.toml')))"
Remove-Item -LiteralPath $backup -Recurse -Force
"""
    )
    assert any(
        line.startswith("ERROR:could not restore the perf manifests") for line in stdout
    ), stdout
    assert "TDS:original tds" in stdout
    assert "BACKUP:original workspace" in stdout


# dumpbin /disasm:nobytes output from real release mssqlodbc.dll builds. The thunks
# continue into the unwind funclet that follows them, so the classifier must stop
# at the first `ret`.
GETDATA_THUNK = """\
  00000001806F9860: push        rbp
  00000001806F9861: sub         rsp,40h
  00000001806F9865: lea         rbp,[rsp+40h]
  00000001806F986A: mov         qword ptr [rbp-8],0FFFFFFFFFFFFFFFEh
  00000001806F9872: movaps      xmm0,xmmword ptr [rbp+30h]
  00000001806F9876: movups      xmmword ptr [rsp+20h],xmm0
  00000001806F987B: call        00000001805FA690
  00000001806F9880: nop
  00000001806F9881: add         rsp,40h
  00000001806F9885: pop         rbp
  00000001806F9886: ret
  00000001806F9887: nop         word ptr [rax+rax+0000000000000000h]
  00000001806F9890: mov         qword ptr [rsp+10h],rdx
  00000001806F9895: push        rbp
  00000001806F9896: sub         rsp,30h
  00000001806F989A: lea         rbp,[rdx+40h]
  00000001806F989E: call        0000000180C38BFF
  00000001806F98A3: ud2
"""
# Seven stack arguments put the call past the tenth instruction.
DESCRIBE_COL_THUNK = """\
  00000001806F9400: push        rbp
  00000001806F9401: sub         rsp,50h
  00000001806F9405: lea         rbp,[rsp+50h]
  00000001806F940A: mov         qword ptr [rbp-8],0FFFFFFFFFFFFFFFEh
  00000001806F9412: movaps      xmm0,xmmword ptr [rbp+30h]
  00000001806F9416: movaps      xmm1,xmmword ptr [rbp+40h]
  00000001806F941A: mov         rax,qword ptr [rbp+50h]
  00000001806F941E: mov         qword ptr [rsp+40h],rax
  00000001806F9423: movups      xmmword ptr [rsp+30h],xmm1
  00000001806F9428: movups      xmmword ptr [rsp+20h],xmm0
  00000001806F942D: call        00000001805E4CF0
  00000001806F9432: nop
  00000001806F9433: add         rsp,50h
  00000001806F9437: pop         rbp
  00000001806F9438: ret
"""
TAIL_CALL_THUNK = """\
  0000000180012340: mov         rcx,qword ptr [rcx]
  0000000180012343: jmp         0000000180045670
"""
GETDATA_BODY = """\
  00000001803B3C30: push        rbp
  00000001803B3C31: push        r15
  00000001803B3C33: push        r14
  00000001803B3C35: push        rsi
  00000001803B3C36: push        rdi
  00000001803B3C37: push        rbx
  00000001803B3C38: sub         rsp,1C8h
  00000001803B3C3F: lea         rbp,[rsp+0000000000000080h]
  00000001803B3C47: mov         qword ptr [rbp+0000000000000138h],0FFFFFFFFFFFFFFFEh
  00000001803B3C52: mov         rax,qword ptr [rbp+00000000000001A8h]
  00000001803B3C59: mov         r10,qword ptr [rbp+00000000000001A0h]
  00000001803B3C60: mov         qword ptr [rbp+0000000000000100h],rcx
  00000001803B3C67: mov         word ptr [rbp+0000000000000134h],dx
  00000001803B3C6E: mov         word ptr [rbp+0000000000000132h],r8w
  00000001803B3C76: mov         qword ptr [rbp+00000000000000F8h],r9
  00000001803B3C7D: mov         qword ptr [rbp+00000000000000F0h],r10
  00000001803B3C84: mov         qword ptr [rbp+00000000000000E8h],rax
  00000001803B3C8B: mov         rax,qword ptr [0000000180FBDAB8h]
  00000001803B3C92: movzx       eax,byte ptr [rax]
  00000001803B3C95: test        al,al
  00000001803B3C97: jne         00000001803B42C3
  00000001803B3C9D: mov         eax,dword ptr [0000000180FBC2D8h]
  00000001803B3CA3: test        eax,eax
  00000001803B3CA5: je          00000001803B3CBF
  00000001803B3CA7: call        qword ptr [0000000180C39540h]
"""


def classify_export(disassembly):
    function = powershell_functions(ODBC_LAB_SCRIPT, "Test-ThunkDisassembly")
    stdout = run_powershell(
        f"""
$ErrorActionPreference = 'Stop'
{function}
$lines = @'
Dump of file mssqlodbc.dll

File Type: DLL
{disassembly}
'@ -split "`r?`n"
try {{ Write-Output "RESULT:$(Test-ThunkDisassembly -Lines $lines)" }}
catch {{ Write-Output "ERROR:$($_.Exception.Message)" }}
"""
    )
    return next(line for line in stdout if line.startswith(("RESULT:", "ERROR:")))


@pytest.mark.skipif(POWERSHELL is None, reason="PowerShell is unavailable")
@pytest.mark.parametrize(
    ("disassembly", "expected"),
    [
        (GETDATA_THUNK, "RESULT:True"),
        (DESCRIBE_COL_THUNK, "RESULT:True"),
        (TAIL_CALL_THUNK, "RESULT:True"),
        (GETDATA_BODY, "RESULT:False"),
        (
            "  0000000180012340: push        rbp\n  0000000180012341: mov         rbp,rsp\n",
            "ERROR:Neither a branch nor a return found in the disassembled export",
        ),
    ],
)
def test_hot_export_classifier_separates_thunks_from_bodies(disassembly, expected):
    assert classify_export(disassembly) == expected


def test_pinned_hot_exports_match_the_inline_always_wrappers():
    source = ODBC_LAB_SCRIPT.read_text(encoding="utf-8")
    listed = re.search(r"\$script:PinnedHotExports = @\((.*?)\)", source, re.S)
    assert listed, "PinnedHotExports not found"
    pinned = set(re.findall(r"'(SQL\w+)'", listed.group(1)))

    api = ROOT / "mssql-odbc" / "src" / "api"
    inlined = set()
    for path in api.glob("*.rs"):
        inlined.update(
            re.findall(
                r"^#\[inline\(always\)\]\npub\(crate\) unsafe fn \w+\([^{]*\{\s*"
                r'crate::ffi_entry!\(\s*"(SQL\w+)"',
                path.read_text(encoding="utf-8"),
                re.M,
            )
        )
    exported = set(
        re.findall(
            r'pub unsafe extern "C" fn (SQL\w+)\(',
            (api / "exports.rs").read_text(encoding="utf-8"),
        )
    )

    assert len(pinned) == 8, pinned
    assert pinned == inlined
    assert pinned <= exported, pinned - exported


@pytest.mark.skipif(POWERSHELL is None, reason="PowerShell is unavailable")
@pytest.mark.parametrize(
    ("ab_mode", "candidate_thunks", "baseline_thunks", "expected", "warning"),
    [
        (True, [], ["SQLGetData", "SQLFetch"], "RESULT:passed", None),
        (
            True,
            ["SQLFetch"],
            [],
            "ERROR:Candidate driver has thunked hot exports: SQLFetch",
            None,
        ),
        (
            False,
            ["SQLFetch"],
            [],
            "RESULT:passed",
            "Candidate driver has thunked hot exports: SQLFetch. "
            "Per-call timings include the thunk; see hot-exports.txt.",
        ),
        (False, [], ["SQLGetData"], "RESULT:passed", None),
    ],
)
def test_runner_rejects_thunked_candidates_only_in_ab_mode(
    tmp_path, ab_mode, candidate_thunks, baseline_thunks, expected, warning
):
    source = ODBC_LAB_SCRIPT.read_text(encoding="utf-8")
    start = source.index("    # A thunked hot export costs")
    block = source[
        start : source.index("    $CandidateState = Save-DriverRegistration", start)
    ]

    def names(thunks):
        return ", ".join(f"'{name}'" for name in thunks)

    stdout = run_powershell(
        f"""
$ErrorActionPreference = 'Stop'
$script:PinnedHotExports = @('SQLGetData', 'SQLFetch')
$script:AbMode = ${str(ab_mode).lower()}
$script:thunks = @{{
    'candidate.dll' = @({names(candidate_thunks)})
    'baseline.dll' = @({names(baseline_thunks)})
}}
$script:queried = @()
function Find-Dumpbin {{ 'stub-dumpbin.exe' }}
function Get-HotExportState {{
    param($Dumpbin, $Driver, $Names)
    $script:queried += "$Dumpbin|$Driver|$($Names -join ',')"
    $state = [ordered]@{{}}
    foreach ($name in $Names) {{ $state[$name] = $script:thunks[$Driver] -contains $name }}
    return $state
}}
$CandidateDriver = 'candidate.dll'
$BaselineDriver = 'baseline.dll'
$ResultsDir = '{tmp_path}'
try {{
{block}
    Write-Output 'RESULT:passed'
}} catch {{ Write-Output "ERROR:$($_.Exception.Message)" }}
$script:queried | ForEach-Object {{ Write-Output "QUERIED:$_" }}
Write-Output "WARNING:$script:HotExportWarning"
"""
    )
    assert expected in stdout, stdout
    assert f"WARNING:{warning or ''}" in stdout, stdout
    vso = [line for line in stdout if line.startswith("##vso[task.logissue")]
    assert vso == ([f"##vso[task.logissue type=warning]{warning}"] if warning else [])
    assert [line for line in stdout if line.startswith("QUERIED:")] == [
        "QUERIED:stub-dumpbin.exe|candidate.dll|SQLGetData,SQLFetch",
        "QUERIED:stub-dumpbin.exe|baseline.dll|SQLGetData,SQLFetch",
    ]
    report = (tmp_path / "hot-exports.txt").read_text(encoding="utf-8-sig").split()
    assert report == [
        word
        for arm, thunks in (
            ("candidate", candidate_thunks),
            ("baseline", baseline_thunks),
        )
        for name in ("SQLGetData", "SQLFetch")
        for word in (arm, name, "THUNK" if name in thunks else "BODY")
    ]


@pytest.mark.skipif(POWERSHELL is None, reason="PowerShell is unavailable")
def test_summary_warning_goes_above_the_comparator_report(tmp_path):
    summary = tmp_path / "summary.md"
    summary.write_text("# ODBC benchmarks\n\n| a | b |\n", encoding="utf-8")
    run_powershell(
        f"""
$ErrorActionPreference = 'Stop'
{powershell_functions(ODBC_LAB_SCRIPT, "Add-SummaryWarning")}
Add-SummaryWarning -Path '{summary}' -Message 'thunked: SQLFetch'
"""
    )
    assert summary.read_text(encoding="utf-8") == (
        "> **Warning:** thunked: SQLFetch\n\n# ODBC benchmarks\n\n| a | b |\n"
    )


def test_summary_warning_is_added_after_the_comparator_writes_the_report():
    source = ODBC_LAB_SCRIPT.read_text(encoding="utf-8")
    comparator = source.index("$compareExitCode = Invoke-Comparator")
    warning = source.index(
        "Add-SummaryWarning -Path (Join-Path $ResultsDir 'summary.md') "
        "-Message $script:HotExportWarning",
        comparator,
    )
    assert warning < source.index("Write-Host '===== summary.md ====='", comparator)