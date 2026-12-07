#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
set -euo pipefail

: "${NATIVE_JSON_REFERENCE_DIR:?NATIVE_JSON_REFERENCE_DIR must name the downloaded reference directory}"

reference_dir="$NATIVE_JSON_REFERENCE_DIR/extracted"
mkdir -p "$reference_dir"
packages=()
case "$(uname -s)" in
    Linux) package_pattern='msodbcsql18*.deb'; driver_pattern='libmsodbcsql*.so.*' ;;
    Darwin) package_pattern='msodbcsql18-*.tar.gz'; driver_pattern='libmsodbcsql*.dylib' ;;
    *) echo "This runner requires Linux or macOS." >&2; exit 1 ;;
esac
while IFS= read -r -d '' package; do
    packages+=("$package")
done < <(find "$NATIVE_JSON_REFERENCE_DIR/publish" -type f -name "$package_pattern" -print0)
if [ "${#packages[@]}" -ne 1 ]; then
    echo "Expected one reference package, found ${#packages[@]}." >&2
    exit 1
fi

echo "Rust revision: ${BUILD_SOURCEVERSION:?BUILD_SOURCEVERSION must identify the tested Rust revision}"
echo "Reference: build 196395, commit f112bcf703ff64cd2e46c9bee606e50289980ea5"
echo "Reference package: ${packages[0]}"
case "$(uname -s)" in
    Linux) dpkg-deb --extract "${packages[0]}" "$reference_dir" ;;
    Darwin) tar -xzf "${packages[0]}" -C "$reference_dir" ;;
esac

drivers=()
while IFS= read -r -d '' driver; do
    drivers+=("$driver")
done < <(find "$reference_dir" -type f -name "$driver_pattern" -print0)
if [ "${#drivers[@]}" -ne 1 ]; then
    echo "Expected one reference driver, found ${#drivers[@]}." >&2
    exit 1
fi
file "${drivers[0]}"
if [ "$(uname -s)" = Darwin ]; then
    export CMAKE_PREFIX_PATH="$(brew --prefix unixodbc)${CMAKE_PREFIX_PATH:+:$CMAKE_PREFIX_PATH}"
    export PKG_CONFIG_PATH="$(brew --prefix krb5)/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
    export OPENSSL_DIR="$(brew --prefix openssl@3)"
    otool -L "${drivers[0]}"
else
    ldd "${drivers[0]}"
fi

reference_ini="$NATIVE_JSON_REFERENCE_DIR/odbcinst.ini"
printf '[ODBC Driver 18 for SQL Server]\nDriver=%s\n' "${drivers[0]}" > "$reference_ini"
bash mssql-odbc/tests/e2e/run_e2e.sh --compare-with-msodbcsql \
    --msodbcsql-ini="$reference_ini" --filter='^json_(result|catalog|parameter)_test(_mt)?$'

python3 - mssql-odbc/tests/e2e/build <<'PY'
import re
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

for leg in ("mssql-odbc", "msodbcsql"):
    root = ET.parse(Path(sys.argv[1]) / f"junit-{leg}.xml").getroot()
    tests = root.findall(".//testcase")
    expected = {
        "json_result_test", "json_result_test_mt",
        "json_catalog_test", "json_catalog_test_mt",
        "json_parameter_test", "json_parameter_test_mt",
    }
    if {test.get("name") for test in tests} != expected or len(tests) != len(expected):
        raise SystemExit(f"{leg} must execute all six JSON result/catalog/parameter CTest entries.")
    if any(test.find(tag) is not None for test in tests for tag in ("skipped", "failure", "error")):
        raise SystemExit(f"{leg} must execute JSON tests without skips or failures.")
    for test in tests:
        if test.get("name").startswith(("json_catalog_test", "json_parameter_test")):
            output = test.findtext("system-out", "")
            if re.search(r"\[\s*SKIPPED\s*\]", output) or not re.search(r"\[\s*PASSED\s*\]\s+[1-9]\d* tests?\.", output):
                raise SystemExit(f"{leg}/{test.get('name')} must execute GoogleTests without skips.")
    print(f"{leg}: all JSON CTest entries passed; catalog/parameter GoogleTests had no skips.")
PY
