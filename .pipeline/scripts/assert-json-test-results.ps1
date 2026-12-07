# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

param(
    [Parameter(Mandatory = $true)]
    [string[]]$Path
)

$ErrorActionPreference = 'Stop'
$expected = @(
    'json_result_test', 'json_result_test_mt',
    'json_catalog_test', 'json_catalog_test_mt',
    'json_parameter_test', 'json_parameter_test_mt'
)

foreach ($file in $Path) {
    [xml]$results = Get-Content -Raw -LiteralPath $file
    $tests = @($results.SelectNodes('//testcase'))
    $names = @($tests | ForEach-Object { $_.GetAttribute('name') })
    if ($tests.Count -ne $expected.Count -or
        @(Compare-Object $expected $names).Count -ne 0) {
        throw "$file must execute exactly the six JSON result/catalog/parameter CTest entries."
    }
    if ($results.SelectNodes('//testcase/skipped | //testcase/failure | //testcase/error').Count -ne 0) {
        throw "$file must execute JSON tests without skips or failures."
    }
    foreach ($test in $tests) {
        $output = $test.SelectSingleNode('system-out')
        if ($null -eq $output -or $output.InnerText -match '\[\s*SKIPPED\s*\]' -or
            $output.InnerText -notmatch '\[\s*PASSED\s*\]\s+[1-9]\d* tests?\.') {
            throw "$file/$($test.GetAttribute('name')) must execute GoogleTests without skips."
        }
    }
    Write-Host "${file}: all six JSON CTest entries and their GoogleTests passed without skips."
}
