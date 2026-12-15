# PowerShell script for running cargo fmt on the workspace, mssql-py-core and mssql-mock-tds-py
# Windows equivalent of bfmt.sh

$ErrorActionPreference = "Stop"

Write-Host "Running cargo fmt on workspace..."
cargo fmt -- --check
if ($LASTEXITCODE -ne 0) {
    Write-Error "Workspace formatting check failed"
    exit $LASTEXITCODE
}

Write-Host "Running cargo fmt on mssql-py-core..."
Push-Location mssql-py-core
try {
    cargo fetch
    cargo fmt -- --check
    if ($LASTEXITCODE -ne 0) {
        Write-Error "mssql-py-core formatting check failed"
        exit $LASTEXITCODE
    }
}
finally {
    Pop-Location
}

Write-Host "Running cargo fmt on mssql-mock-tds-py..."
Push-Location mssql-mock-tds-py
try {
    cargo fetch
    cargo fmt -- --check
    if ($LASTEXITCODE -ne 0) {
        Write-Error "mssql-mock-tds-py formatting check failed"
        exit $LASTEXITCODE
    }
}
finally {
    Pop-Location
}

Write-Host "✓ All formatting checks passed!"
