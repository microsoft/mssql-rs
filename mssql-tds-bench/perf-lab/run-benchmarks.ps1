# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# run-benchmarks.ps1 — perf-lab testScript for mssql-tds (Windows).
#
# Windows equivalent of run-benchmarks.sh. The shared Perf.Test.Job template
# copies the repository to the VM and launches this script from the repo root,
# with SQL_SERVER and SQL_PASSWORD injected as environment variables.
#
# Builds the mssql-tds-bench harness TWICE from the SAME (candidate) working
# tree, swapping ONLY the mssql-tds source (working tree vs a local
# `git worktree` checkout of the commit pinned in baseline-commit.txt), then
# compares with critcmp.

$ErrorActionPreference = 'Stop'

# Native tools (cargo, git, rustup) legitimately write progress to stderr. On
# Windows PowerShell 5.1 (the perf image ships Desktop 5.1) a native command's
# stderr is promoted to a *terminating* error when $ErrorActionPreference is
# 'Stop' — most reliably when the command's streams are redirected — which would
# abort the run on benign output like cargo's "Updating crates.io index". Run
# native commands with the preference relaxed and gate on the real exit code.
function Invoke-Native {
    param([Parameter(Mandatory)][scriptblock]$Command)
    $prev = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $Command
        if ($LASTEXITCODE -ne 0) {
            throw "Native command failed (exit $LASTEXITCODE): $Command"
        }
    } finally {
        $ErrorActionPreference = $prev
    }
}

# Read an integer knob strictly. A bare [int] cast silently ROUNDS a fractional
# string ("1.5" -> 2), which the bash runner rejects outright, so the same
# environment would produce different settings on the two platforms. NumberStyles
# None (no sign, no surrounding whitespace) and the invariant culture match the
# bash guard's `case $x in *[!0-9]*)` exactly.
function Get-IntEnv {
    param([Parameter(Mandatory)][string]$Name, [Parameter(Mandatory)][int]$Default)
    $raw = [Environment]::GetEnvironmentVariable($Name)
    if ($null -eq $raw -or $raw -eq '') { return $Default }
    $parsed = 0
    if (-not [int]::TryParse($raw, [System.Globalization.NumberStyles]::None, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$parsed)) {
        throw "$Name must be a non-negative integer (got: '$raw')."
    }
    return $parsed
}

# Convert a taskset-style CPU list ("16-31", "8,9,10", "8-11,14") into a Win32
# process-affinity bitmask. Returns $null when the list is empty. Mirrors the
# `taskset -c` contract that run-benchmarks.sh consumes on Linux.
function ConvertTo-AffinityMask {
    param([string]$CpuList)
    if ([string]::IsNullOrWhiteSpace($CpuList)) { return $null }
    [long]$mask = 0
    foreach ($part in ($CpuList -split ',')) {
        $p = $part.Trim()
        if ($p -eq '') { continue }
        if ($p -match '^(\d+)-(\d+)$') {
            $lo = [int]$Matches[1]; $hi = [int]$Matches[2]
            if ($lo -gt $hi) { $tmp = $lo; $lo = $hi; $hi = $tmp }
            for ($c = $lo; $c -le $hi; $c++) { $mask = $mask -bor ([long]1 -shl $c) }
        } elseif ($p -match '^\d+$') {
            $mask = $mask -bor ([long]1 -shl [int]$p)
        } else {
            throw "PERF_CLIENT_CPUS/BENCH_CPUS: unrecognized token '$p' (expected CPU numbers or ranges like 16-31)"
        }
    }
    if ($mask -eq 0) { return $null }
    return $mask
}

# Sample effective CPU frequency and busy% once (best-effort). Used to bracket
# each measured pass so we can see whether the second (baseline) pass runs at a
# different frequency or utilization than the first (candidate) — i.e. whether
# the hardware is actually the variable, or something else is (e.g. the client
# contending with SQL Server for cores). Effective MHz = base MHz * %perf/100
# (%perf can exceed 100 under turbo). Temperature is usually unavailable inside
# an Azure guest; it is captured only if the ACPI thermal zone is exposed.
function Get-CpuSample {
    $perf = $null; $freq = $null; $busy = $null; $temp = $null
    try {
        $s = (Get-Counter -Counter @(
            '\Processor Information(_Total)\% Processor Performance',
            '\Processor Information(_Total)\Processor Frequency',
            '\Processor Information(_Total)\% Processor Time') -ErrorAction Stop).CounterSamples
        $perf = [math]::Round($s[0].CookedValue, 1)
        $freq = [math]::Round($s[1].CookedValue, 0)
        $busy = [math]::Round($s[2].CookedValue, 1)
    } catch { }
    # CPU temperature is not exposed to Azure guests (no ACPI thermal zone), so
    # we do not probe it here; the frequency/busy signal above is what matters.
    $eff = if (($null -ne $perf) -and ($null -ne $freq)) { [math]::Round($freq * $perf / 100.0, 0) } else { $null }
    [pscustomobject]@{ PctPerf = $perf; BaseMHz = $freq; EffMHz = $eff; Busy = $busy; TempC = $temp }
}

# Append a labeled CPU sample to the telemetry CSV and echo it to the log.
function Write-CpuSample {
    param([string]$Label)
    $s = Get-CpuSample
    if ($script:TelemetryCsv) {
        ('{0:o},{1},{2},{3},{4},{5},{6}' -f (Get-Date), $Label, $s.PctPerf, $s.BaseMHz, $s.EffMHz, $s.Busy, $s.TempC) |
            Add-Content -Path $script:TelemetryCsv -Encoding utf8
    }
    Write-Host (">>> cpu[{0}] effFreq={1}MHz base={2}MHz %perf={3} busy={4}% temp={5}" -f $Label, $s.EffMHz, $s.BaseMHz, $s.PctPerf, $s.Busy, $s.TempC)
}

# Run a measured `cargo bench` invocation and bracket it with CPU samples. The
# client CPU pinning (when requested) is applied to the harness process before
# these run, so cargo inherits it — see the pinning block below.
function Invoke-Bench {
    param([Parameter(Mandatory)][string]$SaveBaseline, [string]$Filter)
    # Client CPU pinning is applied once to THIS process (see the pinning block
    # below); cargo and the bench binary it spawns inherit the affinity, so we
    # just run cargo the normal way here. Using the call operator (not
    # Start-Process) keeps stdout streaming to the run log and yields a reliable
    # exit code via $LASTEXITCODE. $Filter, when set, is a Criterion benchmark-id
    # regex that limits the run to specific benchmarks (used by auto-confirm).
    Write-CpuSample "$SaveBaseline-start"
    try {
        $benchArgs = @('bench', '-p', 'mssql-tds-bench', '--', '--save-baseline', $SaveBaseline)
        if ($Filter) { $benchArgs += $Filter }
        Invoke-Native { cargo @benchArgs }
    } finally {
        Write-CpuSample "$SaveBaseline-end"
    }
}

# Parse a critcmp comparison table and emit the benchmarks whose candidate ratio
# (the 6th whitespace field) meets or exceeds $Threshold, as objects with
# Name/Ratio. critcmp prints the faster side as 1.00 and the slower side as its
# ratio, so a candidate ratio >= threshold means the candidate regressed.
function Get-CritcmpRegressions {
    param([string]$Comparison, [double]$Threshold)
    foreach ($line in ($Comparison -split "\r?\n")) {
        $f = @($line -split '\s+' | Where-Object { $_ -ne '' })
        if ($f.Count -ge 6 -and $f[1] -match '^[0-9]+\.[0-9]+$' -and $f[5] -match '^[0-9]+\.[0-9]+$') {
            $cand = [double]$f[5]
            if ($cand -ge $Threshold) { [pscustomobject]@{ Name = $f[0]; Ratio = $cand } }
        }
    }
}

# Same parse, but for the other direction: the BASELINE is slower by at least
# $Threshold (its ratio is the 2nd field). These never fail the gate, so without
# a check an implausible "3x faster" would be published unverified.
function Get-CritcmpImprovements {
    param([string]$Comparison, [double]$Threshold)
    foreach ($line in ($Comparison -split "\r?\n")) {
        $f = @($line -split '\s+' | Where-Object { $_ -ne '' })
        if ($f.Count -ge 6 -and $f[1] -match '^[0-9]+\.[0-9]+$' -and $f[5] -match '^[0-9]+\.[0-9]+$') {
            $base = [double]$f[1]
            if ($base -ge $Threshold) { [pscustomobject]@{ Name = $f[0]; Ratio = $base } }
        }
    }
}

# Fast, discarded run that primes SQL Server's buffer pool and the OS page cache
# so the measured pass that follows starts warm. Run before BOTH the candidate
# and baseline passes: the baseline mssql-tds is rebuilt after a long candidate
# pass, which evicts caches, so without a re-warm the baseline looks spuriously
# slower on the I/O-heavy benches (LOB, packet-size). $Filter optionally limits
# it to a Criterion benchmark-id regex.
function Invoke-WarmupPass {
    param([string]$Filter)
    Write-Host (">>> Warm-up pass (discarded)" + $(if ($Filter) { " [$Filter]" } else { "" }) + "...")
    $ow = $env:BENCH_WARMUP_SECS; $os = $env:BENCH_SECS; $oa = $env:BENCH_SAMPLES
    $env:BENCH_WARMUP_SECS = '1'; $env:BENCH_SECS = '1'; $env:BENCH_SAMPLES = '10'
    $wargs = @('bench', '-p', 'mssql-tds-bench', '--', '--save-baseline', 'warmup')
    if ($Filter) { $wargs += $Filter }
    & {
        $ErrorActionPreference = 'Continue'
        cargo @wargs *> $null
    }
    $env:BENCH_WARMUP_SECS = $ow; $env:BENCH_SECS = $os; $env:BENCH_SAMPLES = $oa
}

$RepoRoot   = (Get-Location).Path
$ResultsDir = Join-Path $RepoRoot 'results'
# Baseline pointer — a committed commit SHA. Advancing the baseline requires a
# PR that edits this file, so every move is reviewed and recorded in history.
$BaselineFile = Join-Path $RepoRoot 'mssql-tds-bench/perf-lab/baseline-commit.txt'
New-Item -ItemType Directory -Force -Path $ResultsDir | Out-Null

# CPU telemetry file: bracketed effective-frequency/busy/temp samples written
# around each measured pass (see Write-CpuSample) so we can validate whether CPU
# frequency or contention differs between the candidate and baseline passes.
$script:TelemetryCsv = Join-Path $ResultsDir 'cpu-telemetry.csv'
'timestamp,label,pct_processor_performance,base_freq_mhz,eff_freq_mhz,cpu_busy_pct,temp_c' |
    Set-Content -Path $script:TelemetryCsv -Encoding utf8

# --- Connection (SQL_SERVER / SQL_PASSWORD injected by run-remote) ---
if (-not $env:SQL_SERVER)   { throw 'SQL_SERVER not set' }
if (-not $env:SQL_PASSWORD) { throw 'SQL_PASSWORD not set' }
$env:DB_HOST = $env:SQL_SERVER
if (-not $env:DB_PORT)                 { $env:DB_PORT = '1433' }
if (-not $env:DB_USERNAME)             { $env:DB_USERNAME = 'sa' }
if (-not $env:TRUST_SERVER_CERTIFICATE){ $env:TRUST_SERVER_CERTIFICATE = 'true' }

# The perf lab always has a server provisioned and injected, so a failure to
# connect must FAIL the run, not skip it. This flag makes the benches' try_connect
# panic instead of returning None (see mssql-tds-bench/src/lib.rs); without it an
# unreachable server would skip every benchmark, leave comparison.txt empty, and
# the gate would pass spuriously green.
$env:BENCH_REQUIRE_SERVER = '1'

# --- SQL Server configuration snapshot (validate the instance is tuned) ---
# Dump the effective memory / MAXDOP / cost-threshold / affinity, tempdb file
# placement, durability/recovery, and trace flags so we can confirm the perf
# tuning took and has not drifted. Best-effort — never fail the run over it.
$SqlConfigSql = Join-Path $RepoRoot 'mssql-tds-bench/perf-lab/sql-config-dump.sql'
try {
    $sqlcmdExe = (Get-Command sqlcmd -ErrorAction SilentlyContinue).Source
    if (-not $sqlcmdExe) {
        $probe = 'C:\Program Files\Microsoft SQL Server\Client SDK\ODBC\Tools\Binn\SQLCMD.EXE'
        if (Test-Path $probe) { $sqlcmdExe = $probe }
    }
    if ($sqlcmdExe -and (Test-Path $SqlConfigSql)) {
        Write-Host '>>> Capturing SQL Server configuration snapshot...'
        & {
            $ErrorActionPreference = 'Continue'
            & $sqlcmdExe -S $env:SQL_SERVER -U $env:DB_USERNAME -P $env:SQL_PASSWORD -C -b -y 0 -Y 30 -i $SqlConfigSql |
                Tee-Object -FilePath (Join-Path $ResultsDir 'sql-config.txt')
        }
    } else {
        Write-Host '>>> Skipping SQL config snapshot (sqlcmd or query file not found).'
    }
} catch {
    Write-Host ">>> SQL config snapshot skipped: $($_.Exception.Message)"
}

# --- Toolchain ---
# Reuse the repo's canonical rustup installer (the same script the real CI stages
# use, shipped to the VM at .pipeline\scripts\) rather than a second, drifting
# copy. It passes no --default-toolchain, so the channel in the repo's
# rust-toolchain.toml drives the version the benches build under, and it sets the
# cargo bin dir on the in-process PATH.
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Host '>>> Installing Rust toolchain via .pipeline\scripts\InstallRustup.ps1...'
    & (Join-Path $RepoRoot '.pipeline/scripts/InstallRustup.ps1')
}
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
# Fail loud if the toolchain still isn't available: the lab must not proceed to a
# silent no-op run.
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw 'Rust toolchain install failed: cargo not found after InstallRustup.ps1'
}

# --- git (needed for the baseline worktree) ---
# The Windows Server perf image (RUST-Win22-Sql25-1P) normally ships git, but
# install it if absent using an already provisioned package manager.
if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
    Write-Host '>>> git not found; installing...'
    if (Get-Command winget -ErrorAction SilentlyContinue) {
        winget install --id Git.Git -e --source winget `
            --accept-package-agreements --accept-source-agreements
    } elseif (Get-Command choco -ErrorAction SilentlyContinue) {
        choco install git -y --no-progress
    } else {
        throw 'git is missing; provision Git, winget, or Chocolatey in the perf image before running benchmarks'
    }
    # Refresh PATH so the freshly installed git resolves in this session.
    $env:PATH = [System.Environment]::GetEnvironmentVariable('Path', 'Machine') + ';' +
                [System.Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
        throw 'git installation failed'
    }
}

if (-not (Get-Command critcmp -ErrorAction SilentlyContinue)) {
    Write-Host '>>> Installing critcmp...'
    Invoke-Native { cargo install critcmp --version 0.1.8 --locked }
}

# --- Kernel network tuning for high connection churn ---
# The concurrent_connects benchmark opens tens of thousands of short-lived TCP
# connections, which can exhaust the dynamic port range and fail new connects
# with WSAEADDRNOTAVAIL. Widen the IPv4/IPv6 dynamic port range and shorten the
# TIME_WAIT delay. Best-effort: ignore failures (e.g. insufficient privilege).
Write-Host '>>> Tuning dynamic ports / TIME_WAIT for connection benchmarks...'
try {
    netsh int ipv4 set dynamicport tcp start=1024 num=64511 | Out-Null
    netsh int ipv6 set dynamicport tcp start=1024 num=64511 | Out-Null
    New-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters' `
        -Name 'TcpTimedWaitDelay' -Value 30 -PropertyType DWord -Force | Out-Null
} catch {
    Write-Host ">>> Network tuning skipped: $($_.Exception.Message)"
}

# --- Resolve and verify the baseline commit (from baseline-commit.txt) ---
if (-not (Test-Path $BaselineFile)) {
    throw "Baseline file not found: $BaselineFile"
}
$BaselineCommit = (Get-Content $BaselineFile |
    Where-Object { $_ -notmatch '^\s*(#|$)' } |
    Select-Object -First 1).Trim()
if ($BaselineCommit -notmatch '^[0-9a-fA-F]{40}$') {
    throw "$BaselineFile does not contain a valid 40-character commit SHA (got: '$BaselineCommit')"
}
& git rev-parse --verify --quiet "$BaselineCommit^{commit}" *> $null
if ($LASTEXITCODE -ne 0) {
    throw "Baseline commit '$BaselineCommit' not found in the shipped repository. Ensure the checkout fetches full history."
}
Write-Host ">>> Baseline commit: $BaselineCommit"

# --- Release-grade sampling for the lab ---
# Heavier than the lighter defaults baked into criterion_config() (which keep a
# local `cargo bench` fast). Pre-set any of these to override.
if (-not $env:BENCH_WARMUP_SECS) { $env:BENCH_WARMUP_SECS = '10' }
if (-not $env:BENCH_SECS)        { $env:BENCH_SECS = '30' }
if (-not $env:BENCH_SAMPLES)     { $env:BENCH_SAMPLES = '30' }

# --- Optional CPU pinning (avoid contention with a colocated SQL Server) ---
# Mirror run-benchmarks.sh: when the lab reserves cores for SQL Server and
# publishes the free set via PERF_CLIENT_CPUS (e.g. "16-31"), pin the benchmark
# client to that DISJOINT set so the two do not fight for the same CPUs.
# BENCH_CPUS overrides locally. If neither is set the benchmarks run unpinned.
$BenchCpuList = if ($env:BENCH_CPUS) { $env:BENCH_CPUS } else { $env:PERF_CLIENT_CPUS }
$script:BenchAffinity = ConvertTo-AffinityMask $BenchCpuList
if ($null -ne $script:BenchAffinity) {
    # Pin THIS PowerShell process to the reserved core set; cargo and the bench
    # binary it spawns inherit the affinity mask at creation, so the whole client
    # runs disjoint from SQL Server's cores. Setting affinity on the harness
    # process is more robust than launching each cargo run via Start-Process,
    # whose -PassThru ExitCode is null unless the handle is cached and whose child
    # stdout is lost under the detached scheduled-task wrapper.
    try {
        (Get-Process -Id $PID).ProcessorAffinity = [IntPtr]$script:BenchAffinity
        Write-Host (">>> Pinned benchmark client (this process + children) to CPUs '$BenchCpuList' (affinity 0x{0:X})" -f $script:BenchAffinity)
    } catch {
        Write-Host ">>> WARNING: could not set ProcessorAffinity: $($_.Exception.Message)"
    }
}

# --- Build both sides, then interleave per bench binary --------------------
# Make each benchmark's candidate and baseline measurements adjacent in time
# (cancels the slow drift that otherwise makes the second, baseline pass look
# spuriously slower) by building BOTH bench binaries up front and running them
# per-binary back-to-back instead of all-candidate-then-all-baseline. Criterion
# writes to $env:CRITERION_HOME; both sides point at the shared target/criterion
# so critcmp can compare them. The two sides build into separate target dirs so
# both persist. Interleaving per bench BINARY (not per individual bench) keeps
# setup cost - and total run time - the same as the old two-pass approach.

# Returns @{ bench-name = exe-path } for the built bench binaries. $TargetDir
# sets CARGO_TARGET_DIR so the two sides build into distinct trees.
function Get-BenchBinaries {
    param([Parameter(Mandatory)][string]$TargetDir)
    $bins = @{}
    $prev = $env:CARGO_TARGET_DIR
    $env:CARGO_TARGET_DIR = $TargetDir
    try {
        $lines = & {
            $ErrorActionPreference = 'Continue'
            cargo bench -p mssql-tds-bench --no-run --message-format=json 2>$null
        }
        foreach ($line in $lines) {
            if (-not $line) { continue }
            try { $m = $line | ConvertFrom-Json } catch { continue }
            if ($m.executable -and ($m.target.kind -contains 'bench')) {
                $bins[$m.target.name] = $m.executable
            }
        }
    } finally {
        if ($null -eq $prev) { Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue }
        else { $env:CARGO_TARGET_DIR = $prev }
    }
    $bins
}

# Compile one side's bench binaries with visible output so any compile error
# surfaces in the log and fails the run loudly; Get-BenchBinaries above discards
# cargo's stderr and only extracts paths.
function Invoke-CompileBenches {
    param([Parameter(Mandatory)][string]$TargetDir, [Parameter(Mandatory)][string]$Label)
    Write-Host ">>> Compiling $Label bench binaries ($TargetDir)..."
    $prev = $env:CARGO_TARGET_DIR
    $env:CARGO_TARGET_DIR = $TargetDir
    try {
        Invoke-Native { cargo bench -p mssql-tds-bench --no-run }
    } catch {
        throw "$Label bench compilation failed - see the cargo errors above. $($_.Exception.Message)"
    } finally {
        if ($null -eq $prev) { Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue } else { $env:CARGO_TARGET_DIR = $prev }
    }
}

# Run every bench binary once per side, candidate then baseline back-to-back,
# saving to Criterion baselines $CandName / $BaseName; $Filter optionally limits
# to a Criterion benchmark-id regex. Both binaries write to the shared
# target/criterion via CRITERION_HOME. The child processes inherit the client CPU
# pinning set on this process earlier.
function Invoke-Interleave {
    param([Parameter(Mandatory)][string]$CandName, [Parameter(Mandatory)][string]$BaseName, [string]$Filter)
    $env:CRITERION_HOME = Join-Path $RepoRoot 'target/criterion'
    try {
        foreach ($name in @($script:CandBins.Keys)) {
            $cpath = $script:CandBins[$name]
            $bpath = $script:BaseBins[$name]
            if (-not $bpath) { Write-Host ">>> WARN: no baseline binary for '$name'; skipping"; continue }
            $cargs = @('--bench', '--save-baseline', $CandName); if ($Filter) { $cargs += $Filter }
            $bargs = @('--bench', '--save-baseline', $BaseName); if ($Filter) { $bargs += $Filter }
            Write-Host ">>> [$name] candidate..."
            Invoke-Native { & $cpath @cargs }
            Write-Host ">>> [$name] baseline..."
            Invoke-Native { & $bpath @bargs }
        }
    } finally {
        Remove-Item Env:CRITERION_HOME -ErrorAction SilentlyContinue
    }
}

$CandidateSrc = Join-Path $RepoRoot 'mssql-tds'
$StashedSrc   = Join-Path $RepoRoot '.mssql-tds-candidate'
$BaselineTree = Join-Path ([System.IO.Path]::GetTempPath()) "perf-baseline-$([System.Guid]::NewGuid().ToString('N'))"

# Windows PowerShell 5.1 (what the perf image ships) defaults Get-Content and Set-Content
# to the active ANSI code page, which would transcode a manifest's non-ASCII characters
# into bytes cargo cannot read as UTF-8. Manifests are always read and written as UTF-8
# without a BOM, as the result files written further down already are.
function Read-ManifestLines {
    param([Parameter(Mandatory)][string] $Manifest)
    [System.IO.File]::ReadAllLines($Manifest, [System.Text.Encoding]::UTF8)
}

function Write-ManifestLines {
    param([Parameter(Mandatory)][string] $Manifest, [Parameter(Mandatory)][AllowEmptyCollection()][AllowEmptyString()][string[]] $Lines)
    [System.IO.File]::WriteAllLines($Manifest, $Lines, (New-Object System.Text.UTF8Encoding($false)))
}

# Read the [package] version from a Cargo manifest.
function Get-PackageVersion {
    param([Parameter(Mandatory)][string] $Manifest)
    $inPkg = $false
    foreach ($line in Read-ManifestLines $Manifest) {
        if ($line -match '^\[') { $inPkg = $line -match '^\[package\]'; continue }
        if ($inPkg -and $line -match '^version\s*=\s*"([^"]*)"') { return $Matches[1] }
    }
    return $null
}

# Rewrite the [package] version in a Cargo manifest.
function Set-PackageVersion {
    param([Parameter(Mandatory)][string] $Manifest, [Parameter(Mandatory)][string] $Version)
    $inPkg = $false
    $done  = $false
    $lines = foreach ($line in Read-ManifestLines $Manifest) {
        if ($line -match '^\[') { $inPkg = $line -match '^\[package\]'; $line; continue }
        if ($inPkg -and -not $done -and $line -match '^version\s*=') { $done = $true; "version = `"$Version`""; continue }
        $line
    }
    Write-ManifestLines $Manifest $lines
}

# Cargo resolves every workspace member, and every member's path dev-dependencies,
# even for `cargo bench -p`. A current sibling crate (mssql-odbc, mssql-mock-tds, ...)
# that requests an mssql-tds feature the pinned baseline lacks would fail the baseline
# build. Both builds therefore see only the harness and mssql-tds. Dev-dependencies
# never reach the bench binaries, so dropping them leaves the measured code unchanged.
$BenchWorkspaceMembers = 'mssql-tds mssql-tds-bench'
$WorkspaceManifest = Join-Path $RepoRoot 'Cargo.toml'
$TdsManifest = Join-Path $CandidateSrc 'Cargo.toml'

# Replace the [workspace] members array with the harness alone; Cargo adds mssql-tds as
# its path dependency.
function Set-WorkspaceMembers {
    param([Parameter(Mandatory)][string] $Manifest)
    $inWorkspace = $false
    $skipping = $false
    $replaced = 0
    $lines = foreach ($line in Read-ManifestLines $Manifest) {
        if ($skipping) { $skipping = $line -notmatch '\]'; continue }
        if ($line -match '^\s*\[') { $inWorkspace = $line -match '^\[workspace\]\s*$' }
        if ($inWorkspace -and $line -match '^members\s*=') {
            'members = ["mssql-tds-bench"]'
            $replaced++
            $skipping = $line -notmatch '\]'
            continue
        }
        $line
    }
    if ($replaced -ne 1) { throw "expected one [workspace] members array ($Manifest)" }
    Write-ManifestLines $Manifest $lines
}

# Remove every [dev-dependencies] table, plain or target-specific.
function Remove-DevDependencies {
    param([Parameter(Mandatory)][string] $Manifest)
    $skip = $false
    $lines = foreach ($line in Read-ManifestLines $Manifest) {
        if ($line -match '^\s*\[') { $skip = $line -match '^\[(target\..+\.)?dev-dependencies(\..+)?\]\s*$' }
        if (-not $skip) { $line }
    }
    Write-ManifestLines $Manifest $lines
}

# Fail unless Cargo sees exactly the harness and mssql-tds as workspace members, so a
# manifest shape the rewrites above miss cannot silently reintroduce a sibling crate.
function Confirm-BenchWorkspace {
    $metadata = Invoke-Native { cargo metadata --no-deps --format-version 1 --manifest-path $WorkspaceManifest }
    $members = (($metadata -join "`n" | ConvertFrom-Json).packages.name | Sort-Object) -join ' '
    if ($members -ne $BenchWorkspaceMembers) {
        throw "perf workspace members are '$members', expected '$BenchWorkspaceMembers'."
    }
}

function Initialize-BenchWorkspace {
    Set-WorkspaceMembers $WorkspaceManifest
    Remove-DevDependencies $TdsManifest
    Confirm-BenchWorkspace
}

# Byte-exact on-disk copies of the two manifests Initialize-BenchWorkspace rewrites, so
# the originals stay recoverable even if restoring them fails or the process dies.
function Backup-BenchManifests {
    $dir = Join-Path ([System.IO.Path]::GetTempPath()) "perf-manifests-$([System.Guid]::NewGuid().ToString('N'))"
    New-Item -ItemType Directory -Path $dir | Out-Null
    Copy-Item -LiteralPath $WorkspaceManifest -Destination (Join-Path $dir 'workspace.toml')
    Copy-Item -LiteralPath $TdsManifest -Destination (Join-Path $dir 'mssql-tds.toml')
    $dir
}

# Must follow Restore-CandidateSource so the candidate mssql-tds manifest is the one restored.
# Attempts both manifests; on any failure keeps the backup and reports where it is.
function Restore-BenchManifests {
    param([Parameter(Mandatory)][string] $Backup)
    $failed = @()
    foreach ($pair in @(@('workspace.toml', $WorkspaceManifest), @('mssql-tds.toml', $TdsManifest))) {
        try { Copy-Item -LiteralPath (Join-Path $Backup $pair[0]) -Destination $pair[1] -Force }
        catch { $failed += $pair[1] }
    }
    if ($failed.Count -gt 0) {
        throw "could not restore the perf manifests ($($failed -join ', ')); originals kept in $Backup."
    }
    Remove-Item -LiteralPath $Backup -Recurse -Force
}

# Stamp the candidate's version onto the baseline manifest. CARGO_PKG_VERSION is
# compiled into the driver — DriverVersion::from_cargo_version() goes into the TDS login
# packet and UserAgent::default().driver_version into the login metadata — so stamping
# makes that compiled-in metadata IDENTICAL on both sides. That removes a difference
# between the two builds rather than introducing one.
function Sync-BaselineVersion {
    $manifest = Join-Path $script:CandidateSrc 'Cargo.toml'
    $cand = Get-PackageVersion (Join-Path $script:StashedSrc 'Cargo.toml')
    $base = Get-PackageVersion $manifest
    if (-not $cand -or -not $base) { throw 'could not read [package] version from the mssql-tds manifests.' }
    if ($cand -ne $base) {
        Write-Host ">>> Stamping candidate version $cand onto the baseline mssql-tds manifest (was $base)."
        Set-PackageVersion $manifest $cand
    }
}

function Set-BaselineSource {
    Move-Item $script:CandidateSrc $script:StashedSrc
    Copy-Item -Recurse (Join-Path $script:BaselineTree 'mssql-tds') $script:CandidateSrc
    Sync-BaselineVersion
    Remove-DevDependencies $TdsManifest
    Confirm-BenchWorkspace
}
# Idempotent, and safe on every path that can reach the finally block. Both directories
# are checked: a second call finds no stash, and a Copy-Item failure in Set-BaselineSource
# leaves the stash present with no destination - where an unguarded Remove-Item would
# throw ItemNotFoundException under ErrorActionPreference 'Stop' and strand the candidate
# before Move-Item ever ran. (The bash side needs no such guard; rm -rf no-ops.)
function Restore-CandidateSource {
    if (-not (Test-Path -LiteralPath $script:StashedSrc)) { return }
    if (Test-Path -LiteralPath $script:CandidateSrc) { Remove-Item -Recurse -Force $script:CandidateSrc }
    Move-Item $script:StashedSrc $script:CandidateSrc
}

# A stash here means an earlier run died before restoring (only reachable outside the
# lab, where the VM is rebuilt per run). Refuse rather than proceed: Move-Item moves
# INTO an existing directory, so the live source would nest inside the stale stash and
# the restore would then put the stale tree back without throwing - silent corruption.
# Checked before anything is rewritten, so a refusal leaves nothing to clean up.
function Confirm-NoStaleStash {
    if (Test-Path -LiteralPath $StashedSrc) {
        throw "$StashedSrc already exists - an earlier run did not finish restoring. Move the real mssql-tds source back out of it, remove it, then re-run."
    }
}

function Build-CandidateBenches {
    Write-Host '>>> Building candidate bench binaries (target/)...'
    Invoke-CompileBenches (Join-Path $RepoRoot 'target') 'candidate'
    $script:CandBins = Get-BenchBinaries (Join-Path $RepoRoot 'target')
    if ($script:CandBins.Count -eq 0) { throw 'no candidate bench binaries found' }
}

function Build-BaselineBenches {
    Write-Host ">>> Adding baseline worktree for $BaselineCommit at $BaselineTree..."
    Invoke-Native { git worktree add --detach $BaselineTree $BaselineCommit }
    Write-Host '>>> Building baseline bench binaries (target-base/)...'
    # Set-BaselineSource runs INSIDE the try: it is itself fallible (the version stamping
    # can throw), and from the moment the source moves, any throw must still reach the
    # finally. Restore-CandidateSource is a no-op until the stash exists.
    try {
        Set-BaselineSource
        Invoke-CompileBenches (Join-Path $RepoRoot 'target-base') 'baseline'
        $script:BaseBins = Get-BenchBinaries (Join-Path $RepoRoot 'target-base')
    } finally {
        Restore-CandidateSource
        git worktree remove --force $BaselineTree 2>&1 | Out-Null
    }
    if ($script:BaseBins.Count -eq 0) { throw 'no baseline bench binaries found' }
}

Confirm-NoStaleStash
$manifestBackup = Backup-BenchManifests
try {
    Initialize-BenchWorkspace
    Build-CandidateBenches
    Build-BaselineBenches
    # Warm-up once; interleaving keeps each candidate/baseline pair adjacent so one
    # warm-up is enough to prime SQL Server / the OS caches.
    Invoke-WarmupPass
} finally {
    Restore-BenchManifests $manifestBackup
}

Write-Host '>>> Interleaving candidate/baseline per bench binary...'
Write-CpuSample 'interleave-start'
Invoke-Interleave 'candidate' 'base'
Write-CpuSample 'interleave-end'

# --- Compare ---
Write-Host '>>> Comparing base -> candidate...'
# The critcmp table contains the ± sign (UTF-8). Capture critcmp once and build
# every artifact from that same in-memory string, written as UTF-8 without a BOM,
# so they cannot diverge. Set the console decode to UTF-8 too (guarded: a
# console-less host can reject the setter) so the capture itself is UTF-8-clean.
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

$comparison = & {
    $ErrorActionPreference = 'Continue'
    $out = critcmp base candidate | Out-String
    if ($LASTEXITCODE -ne 0) { throw "critcmp failed (exit $LASTEXITCODE)" }
    $out
}
$comparison = $comparison.TrimEnd()
Write-Host $comparison
[System.IO.File]::WriteAllText((Join-Path $ResultsDir 'comparison.txt'), $comparison + "`n", $Utf8NoBom)

$thr = [double]($env:BENCH_REGRESSION_RATIO)
if (-not $thr) { $thr = 1.05 }
$regressions = @(Get-CritcmpRegressions $comparison $thr)
$impThr = [double]($env:BENCH_IMPROVEMENT_VERIFY_RATIO)
# Same magnitude as the regression threshold by default: a baseline-slower
# anomaly pollutes the recorded numbers (and the run-over-run trend they feed)
# exactly as much as a candidate-slower one, and both directions share one
# re-measure set.
if (-not $impThr) { $impThr = $thr }
# Unlike regressions, improvements are not self-limiting: a PR that genuinely
# optimizes a hot path can turn a dozen benchmarks green at once, and each one
# added to the verify set costs $confirmRuns release-grade re-runs of BOTH sides.
# Cap the set at the largest apparent wins so the re-run budget stays bounded;
# the rest are still reported, just not re-measured.
$impMax = Get-IntEnv 'BENCH_IMPROVEMENT_VERIFY_MAX' 3
if ($impMax -lt 1) { throw "BENCH_IMPROVEMENT_VERIFY_MAX must be >= 1 (got: $impMax); use a higher BENCH_IMPROVEMENT_VERIFY_RATIO to verify fewer." }
$improvementsAll = @(Get-CritcmpImprovements $comparison $impThr | Sort-Object -Property Ratio -Descending)
$improvements = @($improvementsAll | Select-Object -First $impMax)
$impTotal = $improvementsAll.Count
$impSkipped = $impTotal - $improvements.Count
if ($impSkipped -gt 0) {
    Write-Host ">>> $impTotal benchmark(s) look faster by >= $([int][math]::Round(($impThr - 1) * 100, [MidpointRounding]::AwayFromZero))%; verifying the largest $impMax (BENCH_IMPROVEMENT_VERIFY_MAX)."
}
# One re-measure set covers both directions, so the re-runs cost one pass.
$verifyNames = @(@($regressions | ForEach-Object { $_.Name }) + @($improvements | ForEach-Object { $_.Name }) | Select-Object -Unique)

# --- Auto-confirm regressions: re-measure the offenders N times, require a
# --- majority to confirm ---
# A strict gate can trip on a transient single-benchmark outlier - short,
# CPU-bound benches (e.g. the decode microbenches) can swing double digits on a
# shared VM. So re-measure ONLY the benchmarks that tripped - interleaved per
# binary, same as the main run - several times, and keep as a real regression
# only those that trip in a MAJORITY of the re-runs. A true regression reproduces
# consistently; noise does not. Both bench binaries are already built and the
# offenders are a small subset, so the extra re-runs stay cheap.
#   BENCH_CONFIRM_RUNS   (default 4)                - number of re-runs
#   BENCH_CONFIRM_QUORUM (default majority = N/2+1)  - re-runs required to confirm
$confirmRuns = Get-IntEnv 'BENCH_CONFIRM_RUNS' 4
$quorum = Get-IntEnv 'BENCH_CONFIRM_QUORUM' ([int][math]::Floor($confirmRuns / 2) + 1)
# Reject settings that would silently disable the gate rather than tune it:
# 0 re-runs skips the loop and clears every regression, and a quorum above the
# run count can never be met, so nothing is ever confirmed.
if ($confirmRuns -lt 1) { throw "BENCH_CONFIRM_RUNS must be >= 1 (got: $confirmRuns); 0 would clear every regression unconfirmed." }
if ($quorum -lt 1 -or $quorum -gt $confirmRuns) { throw "BENCH_CONFIRM_QUORUM must be between 1 and BENCH_CONFIRM_RUNS (got: $quorum of $confirmRuns)." }
$confirmed = @()
$impConfirmed = @()
$confirmRunComparisons = @()
$tally = @{}
$worstRatio = @{}
$impTally = @{}
$impBest = @{}
if ($verifyNames.Count -gt 0) {
    $filter = (($verifyNames | ForEach-Object { '^' + $_ + '$' }) -join '|')
    if ($regressions.Count -gt 0) { Write-Host (">>> Gate tripped by: " + (($regressions | ForEach-Object { $_.Name }) -join ', ')) }
    if ($improvements.Count -gt 0) { Write-Host (">>> Verifying large apparent improvement(s): " + (($improvements | ForEach-Object { $_.Name }) -join ', ')) }
    Write-Host ">>> Auto-confirm: re-measuring those benchmark(s) ${confirmRuns}x; a result counts only if it reproduces in >= $quorum of $confirmRuns re-runs."
    # One warm-up before the loop; the re-runs are back-to-back so caches stay hot.
    Invoke-WarmupPass $filter
    for ($run = 1; $run -le $confirmRuns; $run++) {
        Write-Host ">>> Auto-confirm re-run $run/$confirmRuns..."
        Invoke-Interleave "candidate_confirm$run" "base_confirm$run" $filter
        $ct = & {
            $ErrorActionPreference = 'Continue'
            $out = critcmp "base_confirm$run" "candidate_confirm$run" | Out-String
            if ($LASTEXITCODE -ne 0) { throw "critcmp (confirm $run) failed (exit $LASTEXITCODE)" }
            $out
        }
        $ct = $ct.TrimEnd()
        Write-Host $ct
        [System.IO.File]::WriteAllText((Join-Path $ResultsDir "confirm-run$run.txt"), $ct + "`n", $Utf8NoBom)
        $confirmRunComparisons += , $ct
        foreach ($r in @(Get-CritcmpRegressions $ct $thr)) {
            if ($tally.ContainsKey($r.Name)) { $tally[$r.Name]++ } else { $tally[$r.Name] = 1 }
            if (-not $worstRatio.ContainsKey($r.Name) -or $r.Ratio -gt $worstRatio[$r.Name]) { $worstRatio[$r.Name] = $r.Ratio }
        }
        foreach ($i in @(Get-CritcmpImprovements $ct $impThr)) {
            if ($impTally.ContainsKey($i.Name)) { $impTally[$i.Name]++ } else { $impTally[$i.Name] = 1 }
            if (-not $impBest.ContainsKey($i.Name) -or $i.Ratio -gt $impBest[$i.Name]) { $impBest[$i.Name] = $i.Ratio }
        }
    }
    # Confirmed = benchmarks that tripped in at least $quorum of the re-runs.
    $confirmed = @($tally.Keys | Where-Object { $tally[$_] -ge $quorum })
    $impConfirmed = @($impTally.Keys | Where-Object { $impTally[$_] -ge $quorum })
}
Remove-Item -Recurse -Force (Join-Path $RepoRoot 'target-base') -ErrorAction SilentlyContinue

# Reconcile each re-measured benchmark's headline number with the gate: replace
# its first-pass ratio with the MEDIAN OF THE RE-RUNS, the same measurements the
# quorum counts. The first pass is excluded deliberately: a benchmark is only
# re-measured because that pass was extreme, so including it re-counts the very
# outlier under test and would give it a tie-breaking vote the gate does not have
# (2-of-4 re-runs clears the gate, yet 3 of those 5 values are trips, so the
# median could stay above the threshold and contradict a passing verdict).
function Get-RatioFor {
    param([string]$Comparison, [string]$Name)
    foreach ($line in ($Comparison -split "\r?\n")) {
        $f = @($line -split '\s+' | Where-Object { $_ -ne '' })
        if ($f.Count -ge 6 -and $f[0] -eq $Name -and $f[1] -match '^[0-9]+\.[0-9]+$' -and $f[5] -match '^[0-9]+\.[0-9]+$') {
            return [double]$f[5] / [double]$f[1]
        }
    }
    return $null
}
function Get-Median {
    param([double[]]$Values)
    if (-not $Values -or $Values.Count -eq 0) { return $null }
    $s = @($Values | Sort-Object); $n = $s.Count
    if ($n % 2) { return $s[[int](($n - 1) / 2)] } else { return ($s[[int]($n / 2 - 1)] + $s[[int]($n / 2)]) / 2 }
}
$overrides = @{}
foreach ($name in $verifyNames) {
    $vals = @()
    foreach ($cc in $confirmRunComparisons) {
        $rr = Get-RatioFor $cc $name
        if ($null -ne $rr) { $vals += $rr }
    }
    if ($vals.Count -gt 0) { $overrides[$name] = Get-Median $vals }
}

# --- Verdict (based on the majority-confirmed regressions) ---
# AwayFromZero to match the bash runner's half-up `printf "%d", x + 0.5`;
# [math]::Round defaults to banker's rounding, which would render an exact .5%
# differently on the two platforms.
$pct = [int][math]::Round(($thr - 1) * 100, [MidpointRounding]::AwayFromZero)
$impPct = [int][math]::Round(($impThr - 1) * 100, [MidpointRounding]::AwayFromZero)
$warn = [char]::ConvertFromUtf32(0x26A0) + [char]::ConvertFromUtf32(0xFE0F)
$check = [char]::ConvertFromUtf32(0x2705)
if ($confirmed.Count -gt 0) {
    $worstName = $confirmed | Sort-Object { $worstRatio[$_] } -Descending | Select-Object -First 1
    $wpct = [int][math]::Round(($worstRatio[$worstName] - 1) * 100, [MidpointRounding]::AwayFromZero)
    $whits = $tally[$worstName]
    $verdict = "$warn $($confirmed.Count) benchmark(s) consistently slower by >=$pct% vs baseline (worst: $worstName +$wpct%, tripped $whits/$confirmRuns re-runs)"
} else {
    $verdict = "$check No benchmark consistently slower by >=$pct% vs baseline"
}

# Emit each benchmark's % change as a compact, colored "diverging bar" markdown
# table (renders with color on the run Summary tab, unlike the fixed-width critcmp
# block). Green = faster, red = slower, one square per ~1%, drawn only outside ±1%.
# $Overrides maps a re-measured offender to its median ratio (marked ⟳).
function Get-EmojiBarTable {
    param([string]$Comparison, [hashtable]$Overrides)
    $g = [char]::ConvertFromUtf32(0x1F7E9)  # green square
    $r = [char]::ConvertFromUtf32(0x1F7E5)  # red square
    if (-not $Overrides) { $Overrides = @{} }
    $rows = @()
    foreach ($line in ($Comparison -split "\r?\n")) {
        $f = @($line -split '\s+' | Where-Object { $_ -ne '' })
        if ($f.Count -ge 6 -and $f[1] -match '^[0-9]+\.[0-9]+$' -and $f[5] -match '^[0-9]+\.[0-9]+$') {
            $name = $f[0]
            if ($Overrides.ContainsKey($name)) {
                $rows += [pscustomobject]@{ Name = $name; Pct = ($Overrides[$name] - 1) * 100; Rem = $true }
            } else {
                $rows += [pscustomobject]@{ Name = $name; Pct = ([double]$f[5] / [double]$f[1] - 1) * 100; Rem = $false }
            }
        }
    }
    $lines = @(
        ('| Benchmark | faster ' + [char]0x25C4 + ' | ' + [char]0x0394 + '% | ' + [char]0x25BA + ' slower |')
        '|---|--:|:--:|:--|'
    )
    foreach ($row in ($rows | Sort-Object Pct)) {
        $p = $row.Pct; $n = [int][math]::Round([math]::Abs($p), [MidpointRounding]::AwayFromZero); if ($n -gt 12) { $n = 12 }
        $gs = ''; $rs = ''
        if ($p -le -1) { $gs = $g * $n } elseif ($p -ge 1) { $rs = $r * $n }
        if ($p -le -0.05) { $lbl = ('{0:0.0}' -f $p) }
        elseif ($p -ge 0.05) { $lbl = ('+{0:0.0}' -f $p) }
        else { $lbl = [char]0x00B1 + '0.0' }
        $mark = if ($row.Rem) { ' ' + [char]0x27F3 } else { '' }
        $lines += "| ``$($row.Name)``$mark | $gs | $lbl | $rs |"
    }
    return $lines
}

$gsq = [char]::ConvertFromUtf32(0x1F7E9)
$rsq = [char]::ConvertFromUtf32(0x1F7E5)
$summaryLines = @(
    '## mssql-tds perf - base -> candidate'
    ''
    "**$verdict**"
    ''
)
if ($regressions.Count -gt 0) {
    $summaryLines += "_Auto-confirm re-measured the initially-tripping benchmark(s) ${confirmRuns}x (interleaved, offenders only). A regression is counted only when it trips in at least $quorum of $confirmRuns re-runs; a benchmark that spikes once but not consistently is treated as transient noise._"
    $summaryLines += ''
}
if ($improvements.Count -gt 0) {
    $summaryLines += "_Benchmark(s) where the baseline looked slower by at least $impPct% were re-measured the same way, so an apparent win that does not reproduce is not reported as real._"
    $summaryLines += ''
}
$summaryLines += @(
    '### Change vs baseline'
    ''
    "_$gsq faster, $rsq slower; 1 square ~ 1% (drawn only for changes of at least 1%); $([char]0x27F3) re-measured (median of re-runs)_"
    ''
)
$summaryLines += (Get-EmojiBarTable $comparison $overrides)
$summaryLines += ''
$summaryLines += @(
    "Baseline commit: ``$BaselineCommit``"
    ''
    '### Raw first-pass measurements'
    ''
    "_Full critcmp table from the initial run. Benchmarks marked $([char]0x27F3) above were re-measured; the chart shows the median and the re-runs are detailed below._"
    ''
    '```'
    $comparison
    '```'
)
if ($regressions.Count -gt 0) {
    $summaryLines += @(
        ''
        '### Regressions (auto-confirm)'
        ''
        ('Initially tripped: ' + (($regressions | ForEach-Object { $_.Name }) -join ', '))
        ''
        '| benchmark | re-runs tripped | worst |'
        '|-----------|-----------------|-------|'
    )
    foreach ($r in $regressions) {
        $hits = if ($tally.ContainsKey($r.Name)) { $tally[$r.Name] } else { 0 }
        if ($worstRatio.ContainsKey($r.Name)) {
            $wcell = '+' + [string][int][math]::Round(($worstRatio[$r.Name] - 1) * 100, [MidpointRounding]::AwayFromZero) + '%'
        } else {
            $wcell = [string][char]0x2014
        }
        $summaryLines += "| $($r.Name) | $hits/$confirmRuns | $wcell |"
    }
    $confList = if ($confirmed.Count -gt 0) { ($confirmed -join ', ') } else { 'none' }
    $summaryLines += @('', "_Confirmed (tripped in >= $quorum/$confirmRuns): ${confList}_", '')
}
if ($improvements.Count -gt 0) {
    $summaryLines += @(
        ''
        '### Large improvements (verification)'
        ''
        "_Baseline slower by at least $impPct%. These never fail the gate; they are re-measured so a one-off artifact is not published as a real gain. A win that **does** reproduce is also worth a look - it can mean the candidate is doing less work rather than the same work faster._"
        ''
    )
    if ($impSkipped -gt 0) {
        $summaryLines += @("_$impTotal benchmark(s) qualified; the largest $impMax were re-measured (``BENCH_IMPROVEMENT_VERIFY_MAX``). The other $impSkipped keep their first-pass numbers in the chart, unverified._", '')
    }
    $summaryLines += @(
        '| benchmark | reproduced | best |'
        '|-----------|------------|------|'
    )
    foreach ($i in $improvements) {
        $ihits = if ($impTally.ContainsKey($i.Name)) { $impTally[$i.Name] } else { 0 }
        if ($impBest.ContainsKey($i.Name)) {
            $ibcell = ('{0:0.00}x faster' -f $impBest[$i.Name])
        } else {
            $ibcell = [string][char]0x2014
        }
        $summaryLines += "| $($i.Name) | $ihits/$confirmRuns | $ibcell |"
    }
    $impList = if ($impConfirmed.Count -gt 0) { ($impConfirmed -join ', ') } else { 'none' }
    $summaryLines += @('', "_Verified (reproduced in >= $quorum/$confirmRuns): ${impList}_", '')
}
if ($verifyNames.Count -gt 0) {
    $summaryLines += @('### Re-run detail (re-measured benchmarks only)', '')
    for ($run = 1; $run -le $confirmRuns; $run++) {
        $summaryLines += @("#### Re-run $run", '', '```', $confirmRunComparisons[$run - 1], '```', '')
    }
}
$summary = $summaryLines -join "`n"
[System.IO.File]::WriteAllText((Join-Path $ResultsDir 'summary.md'), $summary + "`n", $Utf8NoBom)

# Also echo the summary into the log: task.uploadsummary only surfaces it on the
# run's Summary tab, so without this the verdict is invisible when triaging from
# the log alone.
Write-Host ''
Write-Host '===== summary.md ====='
Write-Host $summary
Write-Host '===== end summary.md ====='
Write-Host ''

Copy-Item -Recurse -Force 'target/criterion' (Join-Path $ResultsDir 'criterion') -ErrorAction SilentlyContinue

Write-Host ">>> Done. Results in $ResultsDir"

# Fail the run only on CONFIRMED regressions (tripped in a majority of re-runs).
# Use `throw`, not `exit`: the scheduled-task wrapper relies on its finally block
# to write the EXIT_CODE/DONE sentinels, and `exit` from a called .ps1 terminates
# the whole process and would skip it (leaving run-remote to hang until timeout).
# summary.md names the offenders and shows the auto-confirm re-runs.
if ($confirmed.Count -gt 0) {
    throw "PERF REGRESSION: $verdict"
}
if ($regressions.Count -gt 0) {
    Write-Host ">>> Auto-confirm cleared all $($regressions.Count) initial regression(s) as transient (none tripped in >= $quorum/$confirmRuns); passing."
}
foreach ($i in $improvements) {
    $ihits = if ($impTally.ContainsKey($i.Name)) { $impTally[$i.Name] } else { 0 }
    if ($ihits -lt $quorum) {
        Write-Host ">>> NOTE: apparent improvement in '$($i.Name)' did not reproduce ($ihits/$confirmRuns); reported as a measurement artifact, not a real gain."
    }
}
