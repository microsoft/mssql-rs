# CI dependency setup

`install-deps.sh` installs build dependencies on the Azure Linux 3 CI agent images using `tdnf`. It supports x86_64 and aarch64, requires sudo access, and expects Azure CLI to be preinstalled. Docker must already be installed on x86_64; the script installs and starts it on aarch64.

This is not an Ubuntu developer setup script. It does not install or configure an SSH server or create SSH users.

For local development prerequisites and build instructions, see [Getting Started](../README.md#getting-started) in the root README.

## Server 2016 Schannel reproduction

`test-schannel-2016.ps1` builds a Windows Server Core 2016 client image and runs
the Python row/Arrow bulk-copy TLS matrix using a supplied native wheel.
It requires a **Windows Docker engine with Hyper-V isolation**. Linux containers
cannot run this image. On newer Windows hosts, process isolation is not a
substitute for the build-14393 kernel. The script never switches Docker modes
or stops other containers.

Build the fixed x64 wheel on Windows, then run against a disposable SQL Server
with SQL authentication and no forced encryption (the Optional cases exercise
login-only TLS). The server may be a Linux SQL Server 2022 container on a
separate host reachable by the Windows container. Use that host's reachable
address, not `localhost`, which refers to the client container.

```powershell
python -m maturin build --manifest-path .\mssql-py-core\Cargo.toml --out C:\artifacts\schannel-wheels
$wheels = @(Get-ChildItem C:\artifacts\schannel-wheels\mssql_python_rs-*-cp310-abi3-win_amd64.whl)
if ($wheels.Count -ne 1) { throw "Expected exactly one x64 ABI3 wheel; clean the output directory first." }
# Supply SQL_PASSWORD securely in this process's environment.
$env:DB_USERNAME = "sa"
.\scripts\test-schannel-2016.ps1 `
    -Wheel $wheels[0].FullName `
    -Server "sql-test-host,1433" `
    -OutputDirectory C:\artifacts\schannel-2016
```

The harness installs Python 3.10.11, the VC runtime, and hash-locked test
dependencies from their public distribution endpoints. Installer integrity is
verified before execution. Test dependencies are defined in
`scripts/schannel-2016/requirements.in`; the companion lock pins every
transitive dependency and its CPython 3.10 Windows x64 wheel hash. Only the wheel,
locked requirements, and named test files are sent as build context; credentials
are passed at container runtime.
Regenerate the lock from the repository root using 64-bit CPython 3.10 on
Windows x64 (AMD64) with pip 23.0.1:
`python scripts/schannel-2016/update_requirements.py`.
The updater checks the running interpreter and architecture because pip's
cross-target wheel options do not change how dependency environment markers
are evaluated. Run its host-guard tests with
`python scripts/schannel-2016/test_update_requirements.py`.
It asserts that the client really reports Windows build 14393, imports both
native modules without skips, and runs six cases covering both bulk-copy APIs,
Mandatory TLS, and Optional TLS with both trust settings. Each case checks the
server-reported encryption mode; Optional cases fail if encryption is forced.
JUnit output is saved in the output directory alongside TLS traces. Treat traces
as sensitive test artifacts; do not upload them without checking their contents.

To compare before/after behavior, use separate output directories and invoke
the script first with the published affected wheel and then with the locally
built fixed wheel. A baseline failure is returned as an error, not treated as
a passing reproduction. Server 2016 image availability is not evidence that
the harness has run successfully; the actual Hyper-V-isolated run is required.
