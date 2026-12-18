# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# A/B mode for run-benchmarks.ps1, dot-sourced by it. Arguments arrive as
# key=value tokens from the pipeline's testScriptArgs; with no arguments the
# runner keeps its fixed-baseline regression behaviour. See AB.md.

$script:AbMode = $false
$script:AbScenarios = 'latency+params+orm'
$script:AbFilter = ''
$script:AbPrimary = ''
$script:AbBaseline = 'merge-base'
$script:AbBaselineSource = ''
$script:AbRounds = 30
$script:AbReps = 3
$script:AbBudgetMinutes = 60
$script:AbAa = $true
$script:AbMs = $true
$script:AbSeed = 0

function ConvertTo-AbInt {
    param([Parameter(Mandatory)][string]$Name, [AllowEmptyString()][string]$Value)

    $parsed = 0
    if (-not [int]::TryParse($Value, [System.Globalization.NumberStyles]::None,
            [System.Globalization.CultureInfo]::InvariantCulture, [ref]$parsed) -or
        $parsed -lt 1) {
        throw "A/B: $Name must be a positive integer (got '$Value')"
    }
    return $parsed
}

function ConvertTo-AbBool {
    param([Parameter(Mandatory)][string]$Name, [AllowEmptyString()][string]$Value)

    if ($Value -match '^(true|1|yes)$') { return $true }
    if ($Value -match '^(false|0|no)$') { return $false }
    throw "A/B: $Name must be true or false"
}

function Initialize-AbArguments {
    param([object[]]$Arguments)

    foreach ($argument in @($Arguments)) {
        $text = [string]$argument
        $separator = $text.IndexOf('=')
        if ($separator -lt 1) {
            throw "A/B: unexpected argument '$text' (expected key=value)"
        }
        $key = $text.Substring(0, $separator)
        $value = $text.Substring($separator + 1)
        # run-remote.sh splices the arguments through sed into a wrapper script,
        # so keep values to a character set neither can reinterpret.
        if ($value -notmatch '^[A-Za-z0-9_+./:-]*$') {
            throw "A/B: $key has unsupported characters: '$value'"
        }
        if ($value -eq 'none') { $value = '' }
        switch ($key) {
            'mode' {
                if ($value -eq 'ab') { $script:AbMode = $true }
                elseif ($value -eq 'regression' -or $value -eq '') { $script:AbMode = $false }
                else { throw 'A/B: mode must be ab or regression' }
            }
            'scenarios' {
                if (-not $value) { throw 'A/B: scenarios is required; pass all to run every scenario' }
                $script:AbScenarios = $value
            }
            'filter' {
                # Terms match the base benchmark name, which is all the preflight
                # skip sees; a suffix-only term would run benchmarks unpreflighted.
                if ($value -match 'iterations:|manual_time') {
                    throw 'A/B: filter terms must not name the /iterations:1/manual_time suffix'
                }
                $script:AbFilter = $value
            }
            'primary' { $script:AbPrimary = $value }
            'baseline' { $script:AbBaseline = if ($value) { $value } else { 'merge-base' } }
            'rounds' { $script:AbRounds = ConvertTo-AbInt -Name 'rounds' -Value $value }
            'reps' { $script:AbReps = ConvertTo-AbInt -Name 'reps' -Value $value }
            'budget' { $script:AbBudgetMinutes = ConvertTo-AbInt -Name 'budget' -Value $value }
            'aa' { $script:AbAa = ConvertTo-AbBool -Name 'aa' -Value $value }
            'ms' { $script:AbMs = ConvertTo-AbBool -Name 'ms' -Value $value }
            'seed' { $script:AbSeed = ConvertTo-AbInt -Name 'seed' -Value $value }
            default { throw "A/B: unknown argument '$key'" }
        }
    }
}

function Resolve-AbBaseline {
    # The pinned regression baseline is usually far behind a perf branch, so the
    # default compares against the main commit the candidate branched from: the
    # only difference is then the change under test.
    param([Parameter(Mandatory)][string]$Pinned)

    if ($script:AbBaseline -eq 'pinned') {
        $script:AbBaselineSource = 'pinned (baseline-commit.txt)'
        return $Pinned
    }
    $previousPreference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        if ($script:AbBaseline -eq 'merge-base') {
            & git rev-parse --verify --quiet refs/remotes/origin/main *> $null
            if ($LASTEXITCODE -ne 0) {
                Write-Host '>>> Fetching origin/main for the merge-base baseline...'
                & git fetch --no-tags --quiet origin '+refs/heads/main:refs/remotes/origin/main' | Out-Host
                if ($LASTEXITCODE -ne 0) { throw 'A/B: cannot fetch origin/main; pass baseline=<sha>' }
            }
            $commit = (& git merge-base HEAD refs/remotes/origin/main | Out-String).Trim()
            if ($LASTEXITCODE -ne 0 -or -not $commit) {
                throw 'A/B: no merge-base between HEAD and origin/main'
            }
            $script:AbBaselineSource = 'merge-base(HEAD, origin/main)'
            return $commit
        }
        if ($script:AbBaseline -notmatch '^[0-9a-fA-F]{40}$') {
            throw 'A/B: baseline must be merge-base, pinned, or a 40-character SHA'
        }
        & git rev-parse --verify --quiet "$($script:AbBaseline)^{commit}" *> $null
        if ($LASTEXITCODE -ne 0) {
            & git fetch --no-tags --quiet origin $script:AbBaseline | Out-Host
            if ($LASTEXITCODE -ne 0) {
                throw "A/B: baseline $($script:AbBaseline) is not in the checkout and cannot be fetched"
            }
        }
        $script:AbBaselineSource = 'explicit'
        return $script:AbBaseline
    } finally {
        $ErrorActionPreference = $previousPreference
    }
}

# A = baseline mssql-odbc, B = candidate, A2 = baseline again (A/A control),
# M = Microsoft ODBC (msodbcsql).
function Get-AbArms {
    $arms = @('A', 'B')
    if ($script:AbAa) { $arms += 'A2' }
    if ($script:AbMs) { $arms += 'M' }
    return $arms
}

function Get-AbRoundOrder {
    # Each round runs a random ordering of the arms forward and then backward,
    # so every arm's two legs share the round's midpoint and linear drift
    # cancels. A fixed cycle of orderings let periodic background work land on
    # one arm's slots for a whole Windows run; a seeded shuffle per round turns
    # that into noise. The sequence differs from ab.sh for the same seed.
    param([Parameter(Mandatory)][int]$Round)

    $ordering = @(Get-AbArms)
    $rng = [System.Random]::new($script:AbSeed + $Round)
    for ($i = $ordering.Count - 1; $i -gt 0; $i--) {
        $j = $rng.Next($i + 1)
        $ordering[$i], $ordering[$j] = $ordering[$j], $ordering[$i]
    }
    $back = @($ordering)
    [array]::Reverse($back)
    return @($ordering + $back)
}

function Add-AbText {
    param([Parameter(Mandatory)][string]$Path, [Parameter(Mandatory)][string]$Text)

    [System.IO.File]::AppendAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}

function Get-AbFilterRegex {
    # '+'-separated substrings to the --benchmark_filter regex. Google Benchmark
    # matches the full name, so each term must sit inside the base name, before
    # the fixed suffix: the harness preflights (ab_probe.hpp name_selected) only
    # base-name matches, and a benchmark whose preflight was skipped must never
    # run. Empty terms are dropped, as there; no terms means no filter. '.' is
    # the only regex metacharacter the argument character set admits, and the
    # leading '^' keeps a '-' from turning into Google Benchmark's negative filter.
    param([AllowEmptyString()][string]$Filter)

    $terms = @($Filter -split '\+' | Where-Object { $_ } | ForEach-Object { $_.Replace('.', '\.') })
    if ($terms.Count -eq 0) { return '' }
    return '^.*(' + ($terms -join '|') + ').*/iterations:1/manual_time$'
}

function Invoke-AbLeg {
    param(
        [Parameter(Mandatory)][string]$Scenario,
        [Parameter(Mandatory)][string]$Driver,
        [Parameter(Mandatory)][string]$Output
    )

    $env:ODBC_BENCH_DRIVER = $Driver
    $env:ODBC_BENCH_SCENARIO = $Scenario
    # Every arm uses the same write mode: the regression runner's sequential
    # baseline split exists only because the old pinned baseline lacked arrays.
    $env:ODBC_BENCH_WRITE_MODE = 'parameter_array'
    # Windows Microsoft ODBC takes the spaced spelling, as in Invoke-BenchmarkLeg.
    $env:ODBC_BENCH_PACKET_SIZE_KEYWORD = if ($Driver -eq $script:MicrosoftDriverName) {
        'Packet Size'
    } else {
        'PacketSize'
    }
    $log = [System.IO.Path]::ChangeExtension($Output, '.log')
    $arguments = @(
        "--benchmark_repetitions=$($script:AbReps)",
        "--benchmark_out=$Output",
        '--benchmark_out_format=json'
    )
    $filterRegex = Get-AbFilterRegex -Filter $script:AbFilter
    if ($filterRegex) {
        $arguments += "--benchmark_filter=$filterRegex"
    }
    # The filter is A/B-only; a later regression run in the same session must
    # not inherit it, or its unmatched workloads would skip their preflights.
    $previousFilter = $env:ODBC_BENCH_NAME_FILTER
    $previousPreference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $env:ODBC_BENCH_NAME_FILTER = $script:AbFilter
        & $script:BenchExe @arguments 2>&1 | Out-File -LiteralPath $log -Encoding utf8
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previousPreference
        if ($null -eq $previousFilter) {
            Remove-Item Env:ODBC_BENCH_NAME_FILTER -ErrorAction SilentlyContinue
        } else {
            $env:ODBC_BENCH_NAME_FILTER = $previousFilter
        }
    }
    if ($exitCode -ne 0) {
        Get-Content -LiteralPath $log -Tail 40 | ForEach-Object { Write-Host $_ }
        throw "A/B: leg failed (exit $exitCode): $Scenario with $Driver"
    }
    if ((Test-Path -LiteralPath $Output) -and
        (Select-String -LiteralPath $Output -Pattern '"run_type": "iteration"' -Quiet)) {
        return $true
    }
    # Google Benchmark reports a filter that matches nothing on stderr and exits 0
    # (RunSpecifiedBenchmarks, v1.9.1). Only that is "no match"; any other empty
    # leg is a failure.
    if (Select-String -LiteralPath $log -Pattern 'Failed to match any benchmarks against regex' -SimpleMatch -Quiet) {
        return $false
    }
    Get-Content -LiteralPath $log -Tail 20 | ForEach-Object { Write-Host $_ }
    throw "A/B: scenario '$Scenario' produced no results"
}

# SCRATCH (#939 Arrow diagnosis, never merge): a WPR CPU profile around candidate
# cursorfetch legs, kept for the first two slow and first two fast legs.
$script:S2Wpr = $true
$script:S2Slow = 0
$script:S2Fast = 0

# ab.ps1 runs with ErrorActionPreference=Stop, under which Windows PowerShell
# turns a native command's redirected stderr into a terminating error; wpr
# writes to stderr whenever no session is running, so every call goes through here.
function Invoke-S2Wpr {
    param([string[]]$WprArgs)
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $text = & wpr.exe @WprArgs 2>&1 | Out-String
        [pscustomobject]@{ Code = $LASTEXITCODE; Text = $text }
    } catch {
        [pscustomobject]@{ Code = -1; Text = "$_" }
    } finally {
        $ErrorActionPreference = $previous
    }
}

function Start-S2Trace {
    if (-not $script:S2Wpr -or ($script:S2Slow -ge 2 -and $script:S2Fast -ge 2)) { return $false }
    Invoke-S2Wpr -WprArgs '-cancel' | Out-Null
    $started = Invoke-S2Wpr -WprArgs '-start', 'CPU'
    if ($started.Code -ne 0) {
        Write-Host ">>> S2: wpr -start failed (exit $($started.Code)); tracing off: $($started.Text)"
        $script:S2Wpr = $false
        return $false
    }
    return $true
}

function Stop-S2Trace {
    param([string]$Output, [string]$Name, [string]$TraceDir)
    $us = $null
    try {
        $json = Get-Content -LiteralPath $Output -Raw | ConvertFrom-Json
        $values = @($json.benchmarks | Where-Object { $_.run_type -eq 'iteration' } |
            ForEach-Object { [double]$_.us_per_call } | Sort-Object)
        if ($values.Count -gt 0) { $us = $values[[int][Math]::Floor($values.Count / 2)] }
    } catch {
        Write-Host ">>> S2: could not read $Output for tracing: $_"
    }
    $kind = $null
    if ($null -ne $us) {
        if ($us -gt 14000 -and $script:S2Slow -lt 2) { $kind = 'slow' }
        elseif ($us -lt 12000 -and $script:S2Fast -lt 2) { $kind = 'fast' }
    }
    if (-not $kind) {
        Invoke-S2Wpr -WprArgs '-cancel' | Out-Null
        return
    }
    $etl = Join-Path $TraceDir "$kind-$Name.etl"
    $stopped = Invoke-S2Wpr -WprArgs '-stop', $etl, '-compress'
    if ($stopped.Code -ne 0) {
        Write-Host ">>> S2: wpr -stop -compress failed (exit $($stopped.Code)): $($stopped.Text); retrying without -compress"
        $stopped = Invoke-S2Wpr -WprArgs '-stop', $etl
    }
    Write-Host ">>> S2: $kind trace $etl (us_per_call=$us, exit $($stopped.Code))"
    if ($stopped.Code -eq 0) {
        if ($kind -eq 'slow') { $script:S2Slow++ } else { $script:S2Fast++ }
    } else {
        Write-Host $stopped.Text
        Invoke-S2Wpr -WprArgs '-cancel' | Out-Null
    }
}
function Invoke-AbMeasurement {
    param(
        [Parameter(Mandatory)][string[]]$KnownScenarios,
        [Parameter(Mandatory)][string]$ResultsDir,
        [Parameter(Mandatory)][string]$RepoRoot,
        [Parameter(Mandatory)][string]$CandidateDriver,
        [Parameter(Mandatory)][string]$BaselineDriver,
        [Parameter(Mandatory)][string]$CandidateCommit,
        [Parameter(Mandatory)][string]$BaselineCommit
    )

    if ($script:AbScenarios -eq 'all') {
        $scenarios = $KnownScenarios
    } else {
        $scenarios = @($script:AbScenarios -split '\+' | Where-Object { $_ })
        foreach ($scenario in $scenarios) {
            if ($KnownScenarios -notcontains $scenario) {
                throw "A/B: unknown scenario '$scenario' (known: $($KnownScenarios -join ' '))"
            }
        }
    }

    if ($script:AbSeed -eq 0) {
        $script:AbSeed = [int]([DateTimeOffset]::UtcNow.ToUnixTimeSeconds() % 1000000) + 1
    }
    $abDir = Join-Path $ResultsDir 'ab'
    $manifest = Join-Path $ResultsDir 'ab-legs.tsv'
    $context = Join-Path $ResultsDir 'ab-context.txt'
    New-Item -ItemType Directory -Force -Path $abDir | Out-Null
    if (Test-Path -LiteralPath $manifest) { Remove-Item -LiteralPath $manifest }
    Add-AbText -Path $manifest -Text "round`tscenario`tarm`tposition`tstarted_utc`tseconds`tpath`n"

    $budgetSeconds = $script:AbBudgetMinutes * 60
    $s2TraceDir = Join-Path $ResultsDir 'traces'
    New-Item -ItemType Directory -Force -Path $s2TraceDir | Out-Null
    $clock = [System.Diagnostics.Stopwatch]::StartNew()
    $lastRound = 0.0
    $round = 0
    $order = @()
    $matched = @()
    $unmatched = @()
    Write-Host (">>> A/B: scenarios={0} filter='{1}' primary='{2}' reps={3} max_rounds={4} budget={5}m arms={6}" -f
        ($scenarios -join ' '), $script:AbFilter, $script:AbPrimary, $script:AbReps,
        $script:AbRounds, $script:AbBudgetMinutes, ((Get-AbArms) -join ' '))
    while ($round -lt $script:AbRounds) {
        # Start a round only if one more of the same length still fits the budget.
        if ($round -gt 0 -and ($clock.Elapsed.TotalSeconds + $lastRound) -gt $budgetSeconds) {
            Write-Host ">>> A/B: stopping after $round round(s); another would exceed the budget"
            break
        }
        $round++
        $roundStart = $clock.Elapsed.TotalSeconds
        $order = Get-AbRoundOrder -Round $round
        New-Item -ItemType Directory -Force -Path (Join-Path $abDir "round$round") | Out-Null
        Write-CpuSample "ab-round$round-start"
        foreach ($scenario in $scenarios) {
            for ($position = 0; $position -lt $order.Count; $position++) {
                $arm = $order[$position]
                $driver = switch ($arm) {
                    'B' { $CandidateDriver }
                    'M' { $script:MicrosoftDriverName }
                    default { $BaselineDriver }
                }
                $relative = "ab/round$round/$scenario-$position-$arm.json"
                $legStart = $clock.Elapsed.TotalSeconds
                $startedUtc = [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')
                $legOutput = Join-Path $ResultsDir ($relative -replace '/', '\')
                $s2Trace = $arm -eq 'B' -and $scenario -eq 'cursorfetch' -and (Start-S2Trace)
                try {
                    $hasResults = Invoke-AbLeg -Scenario $scenario -Driver $driver -Output $legOutput
                } catch {
                    if ($s2Trace) { Invoke-S2Wpr -WprArgs '-cancel' | Out-Null }
                    throw
                }
                if ($s2Trace) {
                    Stop-S2Trace -Output $legOutput -Name "r$round-p$position" -TraceDir $s2TraceDir
                }
                if (-not $hasResults) {
                    # A filter aimed at one scenario must not abort the others:
                    # drop a scenario whose first leg matches nothing.
                    if ($round -ne 1 -or $position -ne 0) {
                        throw "A/B: scenario '$scenario' stopped matching filter '$($script:AbFilter)'"
                    }
                    Write-Host ">>> A/B: filter '$($script:AbFilter)' matches nothing in '$scenario'; skipping it"
                    $unmatched += $scenario
                    break
                }
                if ($round -eq 1 -and $position -eq 0) { $matched += $scenario }
                $seconds = [int]($clock.Elapsed.TotalSeconds - $legStart)
                Add-AbText -Path $manifest -Text (
                    "$round`t$scenario`t$arm`t$position`t$startedUtc`t$seconds`t$relative`n")
            }
        }
        Write-CpuSample "ab-round$round-end"
        if ($round -eq 1) {
            if ($matched.Count -eq 0) {
                throw "A/B: filter '$($script:AbFilter)' matches no benchmark in: $($scenarios -join ' ')"
            }
            $scenarios = $matched
        }
        $lastRound = $clock.Elapsed.TotalSeconds - $roundStart
        Write-Host (">>> A/B: round {0}/{1} done in {2:N0}s (order: {3})" -f
            $round, $script:AbRounds, $lastRound, ($order -join ' '))
    }

    $orderText = "mirrored random order per round of: $((Get-AbArms) -join ' ') (seed=$($script:AbSeed))"
    $symbols = Join-Path $s2TraceDir 'symbols'
    New-Item -ItemType Directory -Force -Path $symbols | Out-Null
    Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'target\odbc-candidate\release') -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -in 'mssqlodbc.dll', 'mssqlodbc.pdb' } |
        Copy-Item -Destination $symbols
    Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'target\odbc-bench') -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -in 'mssql_odbc_bench.exe', 'mssql_odbc_bench.pdb' } |
        Copy-Item -Destination $symbols -Force
    Write-Host ">>> S2: traces slow=$($script:S2Slow) fast=$($script:S2Fast); symbols: $((Get-ChildItem $symbols).Name -join ' ')"
    $msText = if ($script:AbMs) { $MicrosoftVersion } else { 'not measured (ms=false)' }
    $filterText = if ($script:AbFilter) { $script:AbFilter } else { 'none' }
    $primaryText = if ($script:AbPrimary) { $script:AbPrimary } else { 'none' }
    $lines = @(
        'mode=ab',
        'platform=windows',
        "candidate_commit=$CandidateCommit",
        "baseline_commit=$BaselineCommit",
        "baseline_source=$($script:AbBaselineSource)",
        "scenarios=$($scenarios -join ' ')",
        "scenarios_without_matches=$(if ($unmatched) { $unmatched -join ' ' } else { 'none' })",
        "filter=$filterText",
        "primary=$primaryText",
        "repetitions_per_leg=$($script:AbReps)",
        "max_rounds=$($script:AbRounds)",
        "budget_minutes=$($script:AbBudgetMinutes)",
        "aa_control=$(if ($script:AbAa) { 1 } else { 0 })",
        "msodbcsql_arm=$(if ($script:AbMs) { 1 } else { 0 })",
        "round_order=$orderText",
        'process_cpu_unit=megacycles (QueryProcessCycleTime, all threads)',
        "msodbcsql=$msText",
        "measurement_minutes=$([int]$clock.Elapsed.TotalMinutes)",
        'write_mode=parameter_array (every arm)',
        'harness=candidate tree, shared by every arm'
    )
    if (Test-Path -LiteralPath $context) { Remove-Item -LiteralPath $context }
    Add-AbText -Path $context -Text (($lines -join "`n") + "`n")

    Invoke-Native {
        & $script:BenchPython (Join-Path $RepoRoot '.pipeline\scripts\analyze-odbc-ab.py') `
            --manifest $manifest --context $context --output-dir $ResultsDir `
            --primary $primaryText
    }
    Write-Host ''
    Write-Host '===== summary.md ====='
    Get-Content -LiteralPath (Join-Path $ResultsDir 'summary.md') -Encoding UTF8 |
        ForEach-Object { Write-Host $_ }
    Write-Host '===== end summary.md ====='
}
