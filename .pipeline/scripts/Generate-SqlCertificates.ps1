# Generate and Install SSL Certificates for SQL Server
# This script creates self-signed certificates for SQL Server TLS encryption

param (
    [string]$InstanceName = "MSSQLSERVER"
)

Write-Host "=== SQL Server Certificate Generation ===" -ForegroundColor Cyan
Write-Host "Instance: $InstanceName" -ForegroundColor Yellow

function Copy-To-Root-Store($cert) {
    Write-Host "Installing certificate to trusted root store..." -ForegroundColor Yellow
    try {
        $certPath = "MyRootCA.cer"
        Export-Certificate -Cert $cert -FilePath $certPath -Type CERT | Out-Null
        Import-Certificate -FilePath $certPath -CertStoreLocation "Cert:\LocalMachine\Root" | Out-Null
        Write-Host "✅ Certificate installed to trusted root store" -ForegroundColor Green
        
        # Clean up temporary file
        Remove-Item -Path $certPath -Force -ErrorAction SilentlyContinue
    } catch {
        Write-Error "Failed to install certificate to root store: $($_.Exception.Message)"
    }
}

$script:SqlDiagnosticsDir = $null

function Get-SqlInstanceIds {
    # Maps instance name (MSSQLSERVER, SQLDEV, ...) to its registry id (MSSQL17.MSSQLSERVER).
    $map = [ordered]@{}
    $key = Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Microsoft SQL Server\Instance Names\SQL" -ErrorAction SilentlyContinue
    if ($key) {
        foreach ($p in $key.PSObject.Properties) {
            if ($p.Name -notlike 'PS*') { $map[$p.Name] = $p.Value }
        }
    }
    return $map
}

function Get-SqlServiceName($instanceName) {
    if ($instanceName -eq "MSSQLSERVER") { return "MSSQLSERVER" }
    return "MSSQL`$$instanceName"
}

function Get-SqlStartupParameters($instanceId) {
    $params = @{}
    $key = Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Microsoft SQL Server\$instanceId\MSSQLServer\Parameters" -ErrorAction SilentlyContinue
    if ($key) {
        foreach ($p in $key.PSObject.Properties) {
            if ($p.Name -like 'SQLArg*' -and $p.Value -match '^-([a-zA-Z])(.*)$') { $params[$Matches[1]] = $Matches[2] }
        }
    }
    if (-not $params['e']) {
        $sqlPath = (Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Microsoft SQL Server\$instanceId\Setup" -ErrorAction SilentlyContinue).SQLPath
        if ($sqlPath) { $params['e'] = Join-Path $sqlPath "Log\ERRORLOG" }
    }
    return $params
}

function Save-SqlDiagnostic($dir, $name, [scriptblock]$collect) {
    $file = Join-Path $dir "$name.txt"
    try {
        & $collect 2>&1 | Out-String -Width 400 | Set-Content -Path $file -Encoding UTF8
    } catch {
        "Collecting $name failed: $($_.Exception.Message)" | Set-Content -Path $file -Encoding UTF8
    }
}

# Reads CERT_KEY_PROV_INFO_PROP_ID from the certificate itself, so the provider and
# container name are known even when the key cannot be opened.
function Get-CertKeyProvInfo($cert) {
    if (-not ('SqlDiag.Crypt32' -as [type])) {
        Add-Type -Namespace SqlDiag -Name Crypt32 -MemberDefinition @'
[DllImport("crypt32.dll", SetLastError = true)]
public static extern bool CertGetCertificateContextProperty(IntPtr pCertContext, uint dwPropId, IntPtr pvData, ref uint pcbData);
'@
    }
    $size = [uint32]0
    if (-not [SqlDiag.Crypt32]::CertGetCertificateContextProperty($cert.Handle, 2, [IntPtr]::Zero, [ref]$size)) { return $null }
    $buf = [System.Runtime.InteropServices.Marshal]::AllocHGlobal([int]$size)
    try {
        if (-not [SqlDiag.Crypt32]::CertGetCertificateContextProperty($cert.Handle, 2, $buf, [ref]$size)) { return $null }
        $ptr = [IntPtr]::Size
        [pscustomobject]@{
            Container = [System.Runtime.InteropServices.Marshal]::PtrToStringUni([System.Runtime.InteropServices.Marshal]::ReadIntPtr($buf, 0))
            Provider  = [System.Runtime.InteropServices.Marshal]::PtrToStringUni([System.Runtime.InteropServices.Marshal]::ReadIntPtr($buf, $ptr))
            ProvType  = [System.Runtime.InteropServices.Marshal]::ReadInt32($buf, 2 * $ptr)
        }
    } finally {
        [System.Runtime.InteropServices.Marshal]::FreeHGlobal($buf)
    }
}

# Machine key files are named <MD5 of the lower-cased container name plus a NUL,
# printed as four little-endian DWORDs>_<MachineGuid>. CAPI hashes the ASCII name,
# CNG the UTF-16 name. Checked against RSACng.Key.UniqueName and
# CspKeyContainerInfo.UniqueKeyContainerName on Windows 11.
function Get-KeyFileNames($container) {
    $guid = (Get-ItemProperty HKLM:\SOFTWARE\Microsoft\Cryptography -ErrorAction SilentlyContinue).MachineGuid
    $md5 = [System.Security.Cryptography.MD5]::Create()
    $name = $container.ToLowerInvariant() + [char]0
    foreach ($enc in [System.Text.Encoding]::ASCII, [System.Text.Encoding]::Unicode) {
        $hash = $md5.ComputeHash($enc.GetBytes($name))
        ((0..3 | ForEach-Object { [BitConverter]::ToUInt32($hash, $_ * 4).ToString('x8') }) -join '') + "_$guid"
    }
}

function Write-SqlKeyDiagnostics($cert, $label) {
    "[$label] Thumbprint: $($cert.Thumbprint)"
    "[$label] Subject: $($cert.Subject)  DnsNames: $(($cert.DnsNameList | ForEach-Object { $_.Unicode }) -join ', ')"
    "[$label] NotBefore: $($cert.NotBefore.ToString('o'))  NotAfter: $($cert.NotAfter.ToString('o'))  HasPrivateKey: $($cert.HasPrivateKey)"

    $info = Get-CertKeyProvInfo $cert
    if ($info) {
        "[$label] Key provider: $($info.Provider)  ($(if ($info.ProvType -eq 0) { 'CNG' } else { "CAPI type $($info.ProvType)" }))  Container: $($info.Container)"
    } else {
        "[$label] Certificate has no key provider property"
    }

    $uniqueName = $null
    try {
        $rsa = [System.Security.Cryptography.X509Certificates.RSACertificateExtensions]::GetRSAPrivateKey($cert)
        if ($rsa -is [System.Security.Cryptography.RSACng]) {
            $uniqueName = $rsa.Key.UniqueName
        } elseif ($rsa -is [System.Security.Cryptography.RSACryptoServiceProvider]) {
            $uniqueName = $rsa.CspKeyContainerInfo.UniqueKeyContainerName
        }
        "[$label] Private key opens: $(if ($rsa) { $rsa.GetType().Name } else { '<none>' })  UniqueName: $uniqueName"
    } catch {
        $err = if ($_.Exception.InnerException) { $_.Exception.InnerException.Message } else { $_.Exception.Message }
        "[$label] Opening the private key failed: $($err.Trim())"
    }

    $names = @($uniqueName)
    if ($info -and $info.Container) { $names += $info.Container; $names += Get-KeyFileNames $info.Container }
    $names = @($names | Where-Object { $_ } | Select-Object -Unique)
    $dirs = "$env:ALLUSERSPROFILE\Microsoft\Crypto\RSA\MachineKeys", "$env:ALLUSERSPROFILE\Microsoft\Crypto\Keys"
    $keyFiles = @(foreach ($d in $dirs) { foreach ($n in $names) { Join-Path $d $n } }) |
        Where-Object { Test-Path -LiteralPath $_ }
    if (-not $keyFiles) { "[$label] No key file found in $($dirs -join ', ') for: $($names -join ', ')" }
    foreach ($f in $keyFiles) {
        "[$label] Key file ACL: $f"
        try {
            (Get-Acl -LiteralPath $f).Access | Format-Table IdentityReference, FileSystemRights, AccessControlType -AutoSize | Out-String -Width 400
        } catch {
            "[$label] Reading the ACL failed: $($_.Exception.Message)"
        }
    }
}

# Two Windows CI runs crashed SQL Server at boot ("misaligned log IOs", then "Hit Fatal
# Error", #1133). That matches SQL Server's failure on disks reporting sectors over
# 4 KB, but a healthy agent on the same image and SKU reported 512-byte logical and
# 4 KB physical sectors with no stornvme override. Logged on every run to show whether
# some agent deployments report a different sector size. See
# https://learn.microsoft.com/troubleshoot/sql/database-engine/database-file-operations/troubleshoot-os-4kb-disk-sector-size
function Get-DiskSectorReport {
    try {
        $instances = Get-SqlInstanceIds
        $volumes = @('C:') + @($instances.Values | ForEach-Object {
            $d = (Get-SqlStartupParameters $_)['d']
            if ($d) { Split-Path -Qualifier $d }
        }) | Sort-Object -Unique
        foreach ($v in $volumes) {
            "=== fsutil fsinfo sectorinfo $v"
            & fsutil.exe fsinfo sectorinfo $v 2>&1 | Out-String -Width 400
        }
        Get-PhysicalDisk -ErrorAction Stop |
            Format-Table FriendlyName, BusType, LogicalSectorSize, PhysicalSectorSize -AutoSize | Out-String -Width 400
        $forced = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\stornvme\Parameters\Device' -ErrorAction SilentlyContinue).ForcedPhysicalSectorSizeInBytes
        "=== stornvme ForcedPhysicalSectorSizeInBytes: $(if ($forced) { $forced -join ', ' } else { '(not set)' })"
    } catch {
        "Reading disk sector sizes failed: $($_.Exception.Message)"
    } finally {
        # PowerShell@2 exits with $LASTEXITCODE; a failed best-effort probe must not fail the step.
        $global:LASTEXITCODE = 0
    }
}

# SQL Server cannot start on a disk whose physical sector is larger than 4 KB unless
# stornvme ForcedPhysicalSectorSizeInBytes is set (applied after a reboot), so a job
# cannot fix this itself. PR builds 202458 and 202459 crashed on agents reporting
# 8192-byte sectors; passing agents in the same pool reported 4096.
function Get-LargeSectorCause($disks, $forced) {
    if ($forced) { return $null }
    $large = @($disks | Where-Object { [int64]$_.PhysicalSectorSize -gt 4096 })
    if ($large.Count -eq 0) { return $null }
    $names = ($large | ForEach-Object { "$($_.FriendlyName) ($($_.PhysicalSectorSize) bytes)" }) -join ', '
    "Likely cause: physical sector size above 4 KB on $names with stornvme ForcedPhysicalSectorSizeInBytes not set. " +
        "SQL Server does not start on such disks; the agent image needs ForcedPhysicalSectorSizeInBytes = '* 4095' " +
        "(takes effect after a reboot). See https://learn.microsoft.com/troubleshoot/sql/database-engine/database-file-operations/troubleshoot-os-4kb-disk-sector-size"
}

function Write-LargeSectorCause {
    try {
        $forced = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\stornvme\Parameters\Device' -ErrorAction SilentlyContinue).ForcedPhysicalSectorSizeInBytes
        $cause = Get-LargeSectorCause (Get-PhysicalDisk -ErrorAction Stop) $forced
        if ($cause) { Write-Host "##[warning]$cause" }
    } catch {
        Write-Host "Checking disk sector sizes failed: $($_.Exception.Message)"
    }
}

# Collects everything needed to explain why SQL Server will not start. Runs only on
# failure; healthy runs never call it. Output goes to a pipeline artifact plus a
# short console summary.
function Invoke-SqlStartupDiagnostics($reason) {
    Write-LargeSectorCause
    try {
        if (-not $script:SqlDiagnosticsDir) {
            $root = if ($env:BUILD_ARTIFACTSTAGINGDIRECTORY) { $env:BUILD_ARTIFACTSTAGINGDIRECTORY } else { $env:TEMP }
            $script:SqlDiagnosticsDir = Join-Path $root "sql-startup-diagnostics"
            New-Item -ItemType Directory -Path $script:SqlDiagnosticsDir -Force | Out-Null
        }
        $stamp = Get-Date -Format 'HHmmss'
        $dir = Join-Path $script:SqlDiagnosticsDir "$stamp-$reason"
        New-Item -ItemType Directory -Path $dir -Force | Out-Null

        $instances = Get-SqlInstanceIds
        $serviceNames = @($instances.Keys | ForEach-Object { Get-SqlServiceName $_ })

        Save-SqlDiagnostic $dir "services" {
            "Boot time: $((Get-CimInstance Win32_OperatingSystem).LastBootUpTime.ToString('o'))  Now: $((Get-Date).ToString('o'))"
            Get-CimInstance Win32_Service | Where-Object { $_.Name -like '*SQL*' } |
                Format-Table Name, State, StartMode, ExitCode, ServiceSpecificExitCode, ProcessId, StartName -AutoSize
            foreach ($s in $serviceNames) { "=== sc.exe queryex $s"; & sc.exe queryex $s; "=== sc.exe qc $s"; & sc.exe qc $s }
        }
        Save-SqlDiagnostic $dir "registry" {
            foreach ($name in $instances.Keys) {
                $id = $instances[$name]
                $base = "HKLM:\SOFTWARE\Microsoft\Microsoft SQL Server\$id\MSSQLServer"
                "=== $name ($id) Parameters"; Get-ItemProperty "$base\Parameters" -ErrorAction SilentlyContinue | Format-List
                "=== $name SuperSocketNetLib"; Get-ItemProperty "$base\SuperSocketNetLib" -ErrorAction SilentlyContinue | Format-List
                "=== $name SuperSocketNetLib\Tcp\IPAll"; Get-ItemProperty "$base\SuperSocketNetLib\Tcp\IPAll" -ErrorAction SilentlyContinue | Format-List
            }
        }
        Save-SqlDiagnostic $dir "certificates" {
            foreach ($name in $instances.Keys) {
                $id = $instances[$name]
                $thumb = (Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Microsoft SQL Server\$id\MSSQLServer\SuperSocketNetLib" -ErrorAction SilentlyContinue).Certificate
                if (-not $thumb) { "[$name] No Certificate configured"; continue }
                $cert = Get-ChildItem Cert:\LocalMachine\My | Where-Object Thumbprint -eq $thumb
                if (-not $cert) { "[$name] Configured certificate $thumb is not in LocalMachine\My"; continue }
                Write-SqlKeyDiagnostics $cert $name
            }
        }
        Save-SqlDiagnostic $dir "paths-and-disks" {
            foreach ($name in $instances.Keys) {
                $p = Get-SqlStartupParameters $instances[$name]
                foreach ($flag in 'd', 'l', 'e') {
                    if ($p[$flag]) { "[$name] -$flag $($p[$flag]) exists=$(Test-Path -LiteralPath $p[$flag])" }
                }
                if ($p['d']) {
                    $data = Split-Path $p['d']
                    "[$name] Data directory $data :"
                    Get-ChildItem -LiteralPath $data -ErrorAction SilentlyContinue | Format-Table Name, Length, LastWriteTime -AutoSize
                }
            }
            Get-PSDrive -PSProvider FileSystem | Format-Table Name, Root, Used, Free -AutoSize
            Get-DiskSectorReport
            "=== Listeners on SQL ports"
            & netstat.exe -ano | Select-String -Pattern ':1433\s|:1434\s'
        }
        # 18453/18454 are successful logins; they would push startup events out of the window.
        Save-SqlDiagnostic $dir "application-events" {
            Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = $serviceNames } -MaxEvents 3000 -ErrorAction Stop |
                Where-Object { $_.Id -notin 18453, 18454 } | Select-Object -First 300 |
                Format-List TimeCreated, ProviderName, Id, LevelDisplayName, Message
        }
        Save-SqlDiagnostic $dir "system-scm-events" {
            Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Service Control Manager' } -MaxEvents 300 -ErrorAction Stop |
                Format-List TimeCreated, Id, LevelDisplayName, Message
        }

        $errorLogs = @()
        foreach ($name in $instances.Keys) {
            $p = Get-SqlStartupParameters $instances[$name]
            if (-not $p['e']) { continue }
            $logDir = Split-Path $p['e']
            $target = Join-Path $dir "logs-$name"
            New-Item -ItemType Directory -Path $target -Force | Out-Null
            Get-ChildItem -LiteralPath $logDir -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -like 'ERRORLOG*' -or $_.Name -like 'SQLDump*' -or $_.Name -like '*.txt' } |
                ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination $target -ErrorAction SilentlyContinue }
            Get-ChildItem -LiteralPath $logDir -ErrorAction SilentlyContinue |
                Format-Table Name, Length, LastWriteTime -AutoSize | Out-String -Width 400 |
                Set-Content -Path (Join-Path $target "_listing.txt") -Encoding UTF8
            $errorLogs += [pscustomobject]@{ Instance = $name; Path = $p['e'] }
        }

        Write-Host "##[group]SQL Server startup diagnostics ($reason)"
        Get-Content (Join-Path $dir "services.txt") | Write-Host
        Get-Content (Join-Path $dir "certificates.txt") | Write-Host
        Get-Content (Join-Path $dir "paths-and-disks.txt") | Write-Host
        foreach ($log in $errorLogs) {
            foreach ($suffix in '', '.1') {
                $f = "$($log.Path)$suffix"
                if (Test-Path -LiteralPath $f) {
                    Write-Host "=== Last 80 lines of $f"
                    Get-Content -LiteralPath $f -Tail 80 -ErrorAction SilentlyContinue | Write-Host
                }
            }
        }
        Write-Host "=== Recent SQL Server Application events"
        try {
            Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = $serviceNames; Level = 1, 2, 3 } -MaxEvents 20 -ErrorAction Stop |
                ForEach-Object { Write-Host "$($_.TimeCreated.ToString('o')) [$($_.ProviderName) $($_.Id)] $($_.Message)" }
        } catch { Write-Host "  (none: $($_.Exception.Message))" }
        Write-Host "=== Recent Service Control Manager events for SQL services"
        try {
            Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Service Control Manager' } -MaxEvents 300 -ErrorAction Stop |
                Where-Object { $_.Message -match 'SQL Server' } | Select-Object -First 20 |
                ForEach-Object { Write-Host "$($_.TimeCreated.ToString('o')) [$($_.Id)] $($_.Message)" }
        } catch { Write-Host "  (none: $($_.Exception.Message))" }
        Write-Host "Full diagnostics: $dir"
        Write-Host "##[endgroup]"
    } catch {
        Write-Host "##[warning]Collecting SQL Server diagnostics failed: $($_.Exception.Message)"
    } finally {
        # sc.exe/netstat.exe exit codes must not fail a step whose restart later succeeds.
        $global:LASTEXITCODE = 0
    }
}

function Publish-SqlStartupDiagnostics {
    if (-not $script:SqlDiagnosticsDir -or -not $env:TF_BUILD) { return }
    # SYSTEM_JOBNAME is "__default" for unnamed template jobs, so use the display name.
    $job = if ($env:SYSTEM_JOBDISPLAYNAME) { $env:SYSTEM_JOBDISPLAYNAME } else { 'job' }
    $attempt = if ($env:SYSTEM_JOBATTEMPT) { $env:SYSTEM_JOBATTEMPT } else { '1' }
    $artifact = ("sql-startup-diagnostics-$job-attempt$attempt" -replace '[^A-Za-z0-9_.-]', '_')
    Write-Host "Publishing SQL Server diagnostics as artifact '$artifact'"
    Write-Host "##vso[artifact.upload containerfolder=$artifact;artifactname=$artifact]$($script:SqlDiagnosticsDir)"
}

# A SQL service that is already stopped with a non-zero exit code crashed before this
# step ran (seen in #1089: both instances at ExitCode 1067 on a fresh agent), so the
# restart below cannot be what broke it.
function Test-SqlServicesHealthyBeforeChanges {
    $crashed = @()
    foreach ($name in (Get-SqlInstanceIds).Keys) {
        $svcName = Get-SqlServiceName $name
        $svc = Get-CimInstance Win32_Service -Filter "Name='$svcName'" -ErrorAction SilentlyContinue
        if ($svc -and $svc.State -eq 'Stopped' -and $svc.StartMode -eq 'Auto' -and $svc.ExitCode -ne 0) {
            $crashed += "$svcName (ExitCode $($svc.ExitCode), ServiceSpecificExitCode $($svc.ServiceSpecificExitCode))"
        }
    }
    if ($crashed.Count -gt 0) {
        Write-Host "##[warning]SQL Server crashed before this step changed anything: $($crashed -join '; ')"
        Invoke-SqlStartupDiagnostics "before-changes"
    }
}

function Restart-SqlServiceSafely($serviceName) {
    # Freshly-provisioned images can leave SQL Server briefly in a start-pending /
    # not-yet-stoppable state (startup database recovery), which makes a plain
    # Restart-Service fail intermittently with "cannot be stopped"
    # (CouldNotStopService). Wait for a steady state, then stop/start with retries.
    $svc = Get-Service -Name $serviceName -ErrorAction Stop

    for ($i = 1; $i -le 30; $i++) {
        $svc.Refresh()
        if ($svc.Status -eq 'Running' -or $svc.Status -eq 'Stopped') { break }
        Write-Host "Waiting for $serviceName to reach a steady state (current: $($svc.Status))..."
        Start-Sleep -Seconds 5
    }

    for ($attempt = 1; $attempt -le 5; $attempt++) {
        try {
            $svc.Refresh()
            if ($svc.Status -ne 'Stopped') {
                Stop-Service -Name $serviceName -Force -ErrorAction Stop
                $svc.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(120))
            }
            Start-Service -Name $serviceName -ErrorAction Stop
            $svc.WaitForStatus('Running', [TimeSpan]::FromSeconds(120))
            Write-Host "SQL service '$serviceName' restarted (attempt $attempt)."
            return
        } catch {
            Write-Host "Restart attempt $attempt for '$serviceName' failed: $($_.Exception.Message)"
            Start-Sleep -Seconds 10
        }
    }
    Invoke-SqlStartupDiagnostics "restart-failed"
    throw "Failed to restart SQL service '$serviceName' after multiple attempts."
}

function New-And-Install-Certificates($instanceName) {
    Write-Output "Instance name received is " + $instanceName
    $certStorePath  = "Cert:\LocalMachine\My"
    $sqlServiceAccount = (Get-WmiObject -Class Win32_Service | Where-Object { $_.Name -like "*$instanceName" }).StartName
    Write-Output $sqlServiceAccount

    # Dynamically detect SQL Server version
    $sqlServerKeys = Get-ChildItem "HKLM:\SOFTWARE\Microsoft\Microsoft SQL Server" -ErrorAction SilentlyContinue
    $versionNumber = $null
    
    foreach ($key in $sqlServerKeys) {
        if ($key.PSChildName -match "MSSQL(\d+)\.$instanceName$") {
            $versionNumber = $Matches[1]
            Write-Output "Detected SQL Server version: MSSQL$versionNumber for instance: $instanceName"
            break
        }
    }
    
    if ($null -eq $versionNumber) {
        throw "Could not detect SQL Server version for instance: $instanceName"
    }

    $cert = New-SelfSignedCertificate -Type SSLServerAuthentication -Subject "CN=$env:COMPUTERNAME" -FriendlyName "SQL Server Test self-signed" -DnsName "$env:COMPUTERNAME",'localhost'  -KeyAlgorithm RSA -KeyLength 2048 -Hash 'SHA256' -TextExtension '2.5.29.37={text}1.3.6.1.5.5.7.3.1' -NotAfter (Get-Date).AddMonths(24) -KeySpec KeyExchange -Provider "Microsoft RSA SChannel Cryptographic Provider" -CertStoreLocation $certStorePath

    $thumbprint = $cert.Thumbprint

    $certificate = Get-ChildItem $certStorePath | Where-Object thumbprint -eq $thumbprint

    $rsaCert = [System.Security.Cryptography.X509Certificates.RSACertificateExtensions]::GetRSAPrivateKey($certificate)

    $fileName = $rsaCert.key.UniqueName

    $path = "$env:ALLUSERSPROFILE\Microsoft\Crypto\RSA\MachineKeys\$fileName"

    $permissions = Get-Acl -Path $path

    $access_rule = New-Object System.Security.AccessControl.FileSystemAccessRule($sqlServiceAccount, 'Read', 'None', 'None', 'Allow')

    $permissions.AddAccessRule($access_rule)

    Set-Acl -Path $path -AclObject $permissions

    $registryPath = "HKLM:\SOFTWARE\Microsoft\Microsoft SQL Server\MSSQL$versionNumber.$instanceName\MSSQLServer\SuperSocketNetLib"
    Write-Output "Using registry path: $registryPath"

    Set-ItemProperty -Path $registryPath -Name "Certificate" -Value $thumbprint

    # Named instances register as MSSQL$<instance>; the default instance is MSSQLSERVER.
    if ($instanceName -eq "MSSQLSERVER") {
        $serviceName = "MSSQLSERVER"
    } else {
        $serviceName = "MSSQL`$$instanceName"
    }

    Restart-SqlServiceSafely -serviceName $serviceName
    Copy-To-Root-Store -cert $cert
}

Get-WmiObject -Class Win32_Service 

(Get-WmiObject -Class Win32_Service | Where-Object { $_.Name -like "*MSSQLSERVER" }).StartName

try {
    Write-Host "##[group]Disk sector sizes"
    Get-DiskSectorReport | Write-Host
    Write-Host "##[endgroup]"
    Test-SqlServicesHealthyBeforeChanges
    New-And-Install-Certificates -instanceName $InstanceName
} finally {
    Publish-SqlStartupDiagnostics
}
