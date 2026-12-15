# escape=`
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

FROM mcr.microsoft.com/windows/servercore:ltsc2016

SHELL ["powershell", "-NoLogo", "-NoProfile", "-Command", "$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue';"]

RUN [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; `
    Invoke-WebRequest -UseBasicParsing https://www.python.org/ftp/python/3.10.11/python-3.10.11-amd64.exe -OutFile C:\python-install.exe; `
    $expectedHash = 'd8dede5005564b408ba50317108b765ed9c3c510342a598f9fd42681cbe0648b'; `
    $actualHash = (Get-FileHash C:\python-install.exe -Algorithm SHA256).Hash; `
    if ($actualHash -ne $expectedHash) { throw "Python installer SHA256 mismatch: expected $expectedHash, got $actualHash" }; `
    $process = Start-Process C:\python-install.exe -ArgumentList '/quiet InstallAllUsers=1 TargetDir=C:\Python Include_test=0 Include_pip=1' -Wait -PassThru; `
    if ($process.ExitCode -notin @(0, 3010)) { throw "Python installation failed: $($process.ExitCode)" }; `
    Remove-Item C:\python-install.exe; `
    Invoke-WebRequest -UseBasicParsing https://aka.ms/vs/17/release/vc_redist.x64.exe -OutFile C:\vc-redist.exe; `
    $signature = Get-AuthenticodeSignature C:\vc-redist.exe; `
    if ($signature.Status -ne 'Valid' -or -not $signature.SignerCertificate -or $signature.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') { throw "VC runtime signature validation failed: $($signature.Status)" }; `
    $process = Start-Process C:\vc-redist.exe -ArgumentList '/install /quiet /norestart' -Wait -PassThru; `
    if ($process.ExitCode -notin @(0, 3010)) { throw "VC runtime installation failed: $($process.ExitCode)" }; `
    Remove-Item C:\vc-redist.exe

WORKDIR C:\harness
COPY *.whl C:\harness\
COPY requirements-harness.txt C:\harness\
RUN C:\Python\python.exe -m pip install --disable-pip-version-check --no-cache-dir --only-binary=:all: --require-hashes -r C:\harness\requirements-harness.txt; `
    if ($LASTEXITCODE -ne 0) { throw 'Test dependency installation failed' }; `
    $wheel = Get-ChildItem C:\harness\*.whl; `
    C:\Python\python.exe -m pip install --disable-pip-version-check --no-cache-dir --no-deps $wheel.FullName; `
    if ($LASTEXITCODE -ne 0) { throw 'Native wheel installation failed' }

COPY conftest.py test_bulkcopy_tls.py pytest.ini run_tests.py C:\harness\
ENTRYPOINT ["C:\\Python\\python.exe", "C:\\harness\\run_tests.py"]
