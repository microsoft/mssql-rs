# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Wheel,

    [Parameter(Mandatory = $true)]
    [string]$Server,

    [Parameter(Mandatory = $true)]
    [string]$OutputDirectory
)

$ErrorActionPreference = "Stop"
$engine = & docker info --format '{{.OSType}}'
if ($LASTEXITCODE -ne 0) {
    throw "Cannot reach the selected Docker engine."
}
if ($engine -ne "windows") {
    throw "Select a Windows Docker engine with Hyper-V isolation support. This script never switches engines."
}
if (-not $env:SQL_PASSWORD) {
    throw "Set SQL_PASSWORD before running this script. It is passed at runtime, never baked into the image."
}

$wheelFile = Get-Item -LiteralPath $Wheel
if ($wheelFile.Name -notmatch '^mssql_python_rs-.+-cp310-abi3-win_amd64\.whl$') {
    throw "Supply an x64 CPython 3.10 ABI3 mssql-python-rs wheel."
}
$root = Split-Path -Parent $PSScriptRoot
$output = [IO.Path]::GetFullPath($OutputDirectory)
New-Item -ItemType Directory -Path $output -Force | Out-Null
$context = Join-Path $output ("build-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $context | Out-Null
$sources = @(
    (Join-Path $PSScriptRoot "schannel-2016\Dockerfile"),
    (Join-Path $PSScriptRoot "schannel-2016\requirements-harness.txt"),
    (Join-Path $PSScriptRoot "schannel-2016\run_tests.py"),
    (Join-Path $root "mssql-py-core\tests\conftest.py"),
    (Join-Path $root "mssql-py-core\tests\test_bulkcopy_tls.py"),
    (Join-Path $root "mssql-py-core\pytest.ini"),
    $wheelFile.FullName
)
$image = "mssql-schannel-2016:" + [Guid]::NewGuid().ToString("N")
$stagedFiles = @()
$imageBuilt = $false
try {
    foreach ($source in $sources) {
        $destination = Join-Path $context ([IO.Path]::GetFileName($source))
        Copy-Item -LiteralPath $source -Destination $destination
        $stagedFiles += $destination
    }
    & docker build --isolation=hyperv --tag $image $context
    if ($LASTEXITCODE -ne 0) {
        throw "Server 2016 image build failed."
    }
    $imageBuilt = $true

    $arguments = @(
        "run", "--rm", "--isolation=hyperv",
        "--mount", "type=bind,source=$output,target=C:\harness\results",
        "--env", "SQL_PASSWORD",
        "--env", "SQL_SERVER=$Server",
        "--env", "SQL_DATABASE=master",
        "--env", "DB_USERNAME",
        "--env", "MSSQL_TDS_TRACE=true",
        "--env", "MSSQL_TDS_TRACE_LEVEL=debug",
        $image
    )
    & docker @arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Server 2016 tests failed. Inspect the container output and $output."
    }
}
finally {
    foreach ($path in $stagedFiles) {
        Remove-Item -LiteralPath $path
    }
    Remove-Item -LiteralPath $context
    if ($imageBuilt) {
        & docker image rm $image
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "Could not remove test image $image."
        }
    }
}
