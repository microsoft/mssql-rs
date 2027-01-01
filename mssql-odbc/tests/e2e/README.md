# ODBC Driver Google Tests

End-to-end tests for the mssql-odbc (Rust) ODBC driver,
built with [Google Test](https://github.com/google/googletest).

This test infrastructure mirrors the gtest layout used by the C++ msodbcsql driver
so tests can be migrated between the two.

## Prerequisites

| Requirement | Windows | Linux / macOS |
|---|---|---|
| **C++17 compiler** | Visual Studio 2022 (17.x) | GCC 7+ or Clang 5+ |
| **CMake** | Ships with VS 2022, or install separately (3.15+) | `sudo apt install cmake` / `brew install cmake` |
| **ODBC headers** | Included with Windows SDK | `sudo apt install unixodbc-dev` / `brew install unixodbc` |
| **Rust toolchain** | Required to build the driver | Same |

> Google Test is fetched automatically by CMake via FetchContent.

## Directory Layout

```
tests/e2e/
├── CMakeLists.txt              # Top-level CMake build
├── include/
│   ├── odbc_test_fixture.h     # Base test fixture & assertion macros
│   ├── odbc_concurrent_test.h  # ODBC_TEST_F: one test body, single- and multithreaded
│   └── odbc_sql_server_types.h # SQL Server ODBC extension types and constants
├── lib/
│   ├── odbc_test_fixture.cpp   # ODBCTest fixture (HENV/HDBC/HSTMT lifecycle)
│   ├── odbc_test_utils.cpp     # Diagnostic helpers
│   └── odbc_test_config.cpp    # Environment-variable based config
├── tests/
│   ├── smoke_test.cpp          # Smoke tests (alloc, connect, query)
│   └── alloc_env_test.cpp      # SQLAllocHandle(ENV) variations
├── check/
│   └── msodbcsql_types_check.cpp # Compile-time check of odbc_sql_server_types.h against msodbcsql.h
├── third_party/                # Reserved for git submodule (unused — using FetchContent)
├── run_e2e.sh                  # Build + test runner (Linux / macOS)
├── build_e2e.sh                # Build-only half for CI artifact reuse (Linux / macOS)
├── run_e2e.ps1                 # Build + test runner (Windows, requires admin)
├── run_mt_test.sh, .gdb        # Launches <name>_mt entries, under gdb in stress runs (Linux / macOS)
└── README.md                   # This file
```

## Quick Start

### Linux / macOS

macOS CI validation runs this suite natively in `Test_MacOS` on an ACES Mac,
using unixODBC and a remote SQL Server reached over the P2S VPN. PR validation
only builds macOS and does not run this suite. The job builds the
Rust `.dylib` and C++ tests, retries failing test executables up to three times,
and publishes JUnit results even when tests fail. Failed tests or missing results
fail the job. This leg tests the Rust driver only, without msodbcsql comparison
or C++ e2e coverage collection.

Query-notification string attributes use explicit `SQLSetStmtAttrW` /
`SQLGetStmtAttrW` calls with UTF-16 buffers. unixODBC does not convert these
vendor-specific buffers when forwarding ANSI calls to a Unicode-only driver.
The attribute suite also covers UTF-16 input at a byte offset; native ARM64
success alone does not establish that the x64 macOS path is alignment-safe.

```bash
# From mssql-odbc/tests/e2e/
./run_e2e.sh

# Verbose CTest output + Rust tracing
./run_e2e.sh --verbose
```

In `--verbose` mode, `run_e2e.sh` defaults to:

- `MSSQL_TDS_TRACE=true`
- `MSSQL_TDS_TRACE_LEVEL=warn,mssqlodbc=debug`

unless those variables are already set in your environment.

To override the verbose default filter:

```bash
MSSQL_TDS_TRACE_LEVEL="warn,mssqlodbc=trace" ./run_e2e.sh --verbose
```

### Small-stack connection regression

On POSIX platforms, `small_stack_connect_test` connects and fetches a row through
the Driver Manager on an explicitly sized pthread, and checks that a rejected
login reports `28000` on the same stack. Its separate executable also
covers cold driver/TLS initialization. The native stack size of the existing
`ODBC_TEST_F` workers is unchanged.

`run_e2e.sh --release` and `build_e2e.sh --release` configure a 128 KiB stack,
matching musl's default application-thread budget. Debug/coverage drivers use
512 KiB for unoptimized frames. When configuring CMake directly, pass
`-DODBC_E2E_RELEASE_DRIVER=ON` for a release driver; the default is OFF.
The regression runs in the normal POSIX suite, including PR validation, rather
than relying solely on the post-merge Alpine matrix.
On a crash, CTest's failure output shows the worker stack size and last
operation reached without printing the connection string.

### Comparing against msodbcsql 18

`json_result_test` requires a server with the JSON type and a JSON-enabled
reference build for native parity (ADO work items
[50718](https://sqlclientdrivers.visualstudio.com/DefaultCollection/_workitems/edit/50718)
and [50719](https://sqlclientdrivers.visualstudio.com/DefaultCollection/_workitems/edit/50719)).
It records `SQL_DRIVER_VER` and skips only the reference leg when that driver
describes JSON as a downlevel SQL type instead of `SQL_SS_JSON`; the Rust leg
still asserts native metadata and conversions. Such a skip is not native parity
evidence. Its length probes use non-null, terminator-only text buffers because
the Windows Driver Manager rejects null target pointers.

`json_parameter_test` uses the same native-metadata probe for the reference
driver. A downlevel retail leg is skipped, not counted as native parameter
parity.

`run_e2e.sh` can rerun the same gtest suite against the Microsoft C++ driver
and print a parity table — useful for spotting behavioral divergence between
the two drivers.

```bash
# Default ini path: /etc/odbcinst.ini
./run_e2e.sh --compare-with-msodbcsql

# Custom ini path
./run_e2e.sh --compare-with-msodbcsql --msodbcsql-ini=/opt/msodbcsql/odbcinst.ini
```

The two drivers register under **different** names, so both can be installed
side by side:

| Leg | Driver name (`ODBC_TEST_DRIVER`) |
|---|---|
| `mssql-odbc` | `ODBC Driver 18 for SQL Server (Rust)` |
| `msodbcsql` | `ODBC Driver 18 for SQL Server` |

Each leg exports `ODBC_TEST_DRIVER` so the same test binaries connect through
the right driver. Setting `ODBC_TEST_CONNSTR` overrides the whole connection
string and would pin both legs to one driver, so comparison mode rejects it.

The script exits `0` only if **both** runs pass *and* every test reaches the
same verdict in both legs. A divergence, a shared failure, or a test that ran
in only one leg fails the run:

```
Summary: 15 parity, 1 divergence(s), 0 shared failure(s), 0 skipped
=== Parity check FAILED (mssql-odbc rc=0, msodbcsql rc=0, parity rc=1) ===
```

### Native narrow fetch expectations

`SQL_C_CHAR` fetch output defaults to the Windows system ANSI code page (`GetACP`)
or the supported active Unix `LC_CTYPE` encoding, with UTF-8 as the fallback for
C/POSIX and unsupported locales. The usual test process starts in the C locale;
this does not mean every Unix application receives UTF-8.
Use `ODBCTestUtils::Utf8ToNativeClient` to convert UTF-8 expected text into native
**output** bytes. Do not use it for narrow parameter input (still UTF-8 until
AB#47565), `SQL_C_WCHAR` expectations, or raw `SQL_C_BINARY` wire bytes.
Compare native output with explicit byte lengths, not C-string semantics:
UTF-32LE contains embedded zero bytes. Chunk helpers use sentinel-filled buffers
for truncated chunks and the final successful call's indicator to locate the
terminator, preserving embedded zeros without counting initialized padding.

`GetDataUtf16Test.NativeClientChar*` covers ordinary/MAX varchar and nvarchar,
server collations different from the client, terminator-only probes, tiny
continuations, final byte lengths, and native code-page-loss warning semantics.
Fitting conversions remain successful without warnings even with
`SQL_COPT_SS_WARN_ON_CP_ERROR` enabled; lossy truncation exercises the diagnostic
path with the flag both disabled and enabled. Carry
tests that need UTF-8 expansion skip on both drivers when the active native
encoding cannot create that carry; measured source-decoder divergences retain
their separate reference-driver skips.
The DBCS text-to-binary continuation regression requires an ASCII-compatible
client encoding: its binary continuation returns wire bytes, not UTF-32LE
converted carry.

`client_code_page_test` adds isolated client-code-page runs for the SQL Server
collation code pages (437, 850, 874, 932, 936, 949, 950, 1250-1258, and 65001)
for collation transcoding, narrow `SQLGetData` chunking, UTF-16 surrogate
streaming, and PLP/bound-column lengths. `run_e2e.ps1`, `run_e2e.sh`,
and `build_e2e.sh` build the driver with the private
`e2e-test-client-code-page` feature; shipped release driver builds do not enable it.
CTest sets `MSSQL_ODBC_TEST_CLIENT_CODE_PAGE` before each process starts. An
invalid value fails `SQLAllocHandle(SQL_HANDLE_DBC)` with `HY000`, and the
override does not change the default system-locale path when the variable is
absent. On the msodbcsql comparison leg,
which has no override, a run executes only on Windows when its code page matches
`GetACP()`; the other runs skip.
Each run probes for a host converter before connecting and skips the whole leg
when one is unavailable (musl before 1.2.5, as on Alpine 3.18, has no `cp932`;
RHEL needs `glibc-gconv-extra` for CP932 and CP1251). CTest reports those legs
as skipped with return code 77.

### Intentional divergence: `SKIP_IF_COMPARING_MSODBCSQL()`

Some tests assert behavior that is deliberately stricter in the Rust driver than
in msodbcsql — for example rejecting an invalid connection-attribute value with
`HY024` where msodbcsql accepts it. Comparing those on the reference leg would
always report a divergence and fail the run, even though the difference is
intended.

The escape hatch is `SKIP_IF_COMPARING_MSODBCSQL()` (defined in
`include/odbc_test_fixture.h`). Each leg exports `ODBC_TEST_TARGET`
(`mssql-odbc` on the Rust leg, `msodbcsql` on the reference leg); the macro
`GTEST_SKIP()`s when it sees `msodbcsql`. The test still runs — and asserts — on
the Rust leg, so its coverage is preserved; it is simply not run on the reference
leg, so there is nothing to diverge.

Prefer this over inline `if (ODBC_TEST_TARGET == ...)` guards around individual
assertions. An inline guard that changes what a test asserts per leg still
reports `PASS`/`PASS`, which hides the fact that the two drivers behaved
differently at all. Skipping the whole case on the reference leg keeps the
comparison honest; put a genuinely reference-incompatible case in its own test
(as `DriverConnectLiveTest.InvalidConnectionAttributeValuesRejected` is) so the
surrounding parity assertions still compare.

**One carve-out: a test dedicated to a single registered divergence may assert
per leg.** When a case exists only to pin one documented difference — it is in
its own test, it covers nothing else, and it has a numbered entry in
[`docs/parity-deviations.md`](../../docs/parity-deviations.md) — spelling out
what *each* driver returns is better than skipping the reference leg, because it
keeps measuring the reference instead of asserting the divergence from memory. A
build where msodbcsql stops behaving as recorded then fails the test rather than
going unnoticed. `ColAttributeLiveTest.EmptyVariantProbeReturnsSuccessWithoutWarning`
(registry entry 13) is the precedent.

The hazard the preference above guards against is a per-leg guard wrapped around
*some* assertions inside a broader test, where `PASS`/`PASS` conceals a
difference nobody chose. That remains discouraged, and
`SKIP_IF_COMPARING_MSODBCSQL()` remains the right tool for a case that asserts
mssql-odbc-specific behavior the reference does not share at all. This carve-out
matches §2.1 of
[`.github/instructions/mssql-odbc.instructions.md`](../../../.github/instructions/mssql-odbc.instructions.md),
which admits the macro for three reasons — reference-incompatible behavior, a
measured divergence, or a documented gap tracked by a work item — and asks that
anything else assert on both legs. When the divergence is measured, asserting
both legs records the measurement continuously.

**Granularity:** ctest compares at the *ctest-entry* level — each `*_test`
executable is one ctest case, or two when it uses `ODBC_TEST_F` (`<name>` and
`<name>_mt`, see step 4 of "Writing a New Test"), and the parity table is keyed
on that entry name, not on individual gtest cases. A gtest skip is not a failure, so a case
guarded by `SKIP_IF_COMPARING_MSODBCSQL()` leaves its binary passing on both
legs: it shows up as `parity`, not `skipped`. The `skipped (not compared)`
verdict only appears when an *entire* entry is skipped in one leg. Either way
the divergent assertions never execute on the reference leg.

Set `ODBC_E2E_FULL_TEST_OUTPUT=1` to retain complete passed-test output in JUnit.
The private native JSON comparison uses this to inspect GoogleTest execution
and skips; CTest's default output limit can otherwise remove the summary.
Normal runs retain CTest's default limit.

The temporary PR #920 validation stage runs the Rust JSON result/catalog suites
and rejects skipped or unexecuted tests. It does not download the private
JSON-enabled reference driver or claim a native comparison.

CI runs this comparison on the Linux x64 PR build, which owns a SQL Server in
docker. `.pipeline/scripts/containerized-odbc-e2e.sh` installs a pinned
`msodbcsql18` from `packages.microsoft.com` when `ODBC_E2E_COMPARE=1`.

Run new or changed parity tests against both drivers before pushing. For output-parameter tests, change pending bindings before fetching can consume the return tokens, and inspect diagnostics immediately after each result-draining API call. A later `SQLMoreResults` call need not preserve a diagnostic already reported by `SQLFetch`. Keep exact SQLSTATE and output-value assertions, including single-delivery checks, rather than skipping the reference leg.

Exercise warning-bearing output tails with a nonempty final rowset (for example, one row with `SQL_ATTR_ROW_ARRAY_SIZE=2`). With the pinned Linux reference driver, unixODBC hides warnings returned alongside an empty `SQL_NO_DATA` fetch. The nonempty rowset keeps the warning observable and permits exact `SQL_SUCCESS_WITH_INFO`/SQLSTATE assertions on both drivers. `output_params_test` records `SQL_DRIVER_VER` in its test properties; verify Linux as well as Windows rather than extrapolating between Driver Managers.

### Failure modes that are never silently green

Setup DML must account for zero affected rows: deleting from an empty table returns `SQL_NO_DATA` under ODBC 3.x. Assert that result explicitly when zero rows are expected; do not treat it as an execution error or broadly relax the assertions on the operation under test.

Both runners abort — locally and in CI — when:

- the Rust driver build (`cargo build` / `cargo rustc`) or either `cmake` invocation exits non-zero.
- A ctest leg executes zero tests. ctest exits `0` and prints
  `No tests were found!!!` in that case, which previously turned a broken CMake
  configure into a passing run reporting `0 parity`.
- Any test diverges between the two legs (comparison mode).

In CI the scripts additionally dump `CMakeOutput.log`, `CMakeError.log`,
`LastTest.log`, and the discovered test executables, since there is no working
copy left to inspect afterwards.

### Collecting coverage

`run_e2e.sh --coverage` builds the Rust driver with LLVM source-based
instrumentation so the driver code exercised by the C++ tests — which load the
`.so` through the unixODBC Driver Manager as separate processes — is measured.
It writes a Cobertura report for `mssql-tds` + `mssql-odbc` (the cdylib
statically links `mssql-tds`, so both are covered).

```bash
# Report to the default path: <repo>/target/cobertura-odbc-e2e.xml
./run_e2e.sh --coverage

# Custom output path
./run_e2e.sh --coverage=/tmp/odbc-e2e.xml
```

This uses the same mechanism as `dev/test-python.sh --coverage`: everything runs
through `cargo llvm-cov` (`show-env` to instrument the build, `report` to emit
the report), so the LLVM version that reads the `.profraw` always matches the
rustc that produced the instrumented `.so`. In CI, the Linux x64 PR build sets
`ODBC_E2E_COVERAGE=1`, publishes the report as `CoberturaCoverageOdbcE2E_Linux`,
and the Merge Coverage stage unions it into the merged report behind the PR coverage comment.

### Cancellation PR coverage

`cancel_test` is registered on every platform, including the Windows Driver
Manager (`odbc32`) and unixODBC. The tests live under
[`tests/multithreaded_tests/`](tests/multithreaded_tests/). Run them on both
driver legs; they record `SQL_DRIVER_VER`. Coverage includes execute, fetch,
MoreResults, immediate cancel-then-close, final SQLParamData, and a blocked
SQLPutData packet followed by connection reuse. MoreResults has the explicitly
approved return-code difference in [registry entry 27](../../docs/parity-deviations.md).

The write test uses a loopback TCP proxy which forwards TLS unchanged and
temporarily stops reading client bytes. It asserts that the write and cancel
are pending before resuming forwarding, then verifies HY008 and a live,
reusable connection. It needs `ODBC_TEST_SERVER` as a direct TCP endpoint
(host or host,port); a DSN, full connection-string override, or named instance
cannot be routed by this proxy and is reported as skipped.

The Unix runner creates temporary registrations with `Threading=1` for both
drivers, without modifying the installed reference registration. unixODBC
locks `SQLCancel` only at level 3, so at 1 the cross-thread cancel still
reaches the driver while the other call runs (see "How the scripts register
the driver"). Rust tests cover
buffer-only DAE calls, token-publication races, simultaneous cancellers,
indefinitely stalled writes, and missing acknowledgement deadlines.

To select just this test executable:

```bash
./run_e2e.sh --filter='^cancel_test$' --compare-with-msodbcsql
```

```powershell
.\run_e2e.ps1 -FilterTests '^cancel_test$' -CompareWithMsodbcsql
```

### Session recovery diagnostics

`session_recovery_test` uses a loopback relay to break an idle connection and
refuse reconnects. Two successive calls must each report `08S01` followed by
`IMC01` on exhaustion, or only `HYT00` when the query deadline prevents the
next retry. Set `ODBC_TEST_SERVER` to a direct TCP endpoint and supply
`ODBC_TEST_UID` and `ODBC_TEST_PWD`; a full connection-string override, named
instance or integrated login skips these cases.

### Windows (requires Administrator)

```powershell
# From mssql-odbc\tests\e2e\
.\run_e2e.ps1
```

Like `run_e2e.sh`, it can rerun the suite against msodbcsql 18 and print a
parity table. The Rust driver registers under its own name, so no registry swap
happens between the two legs, and the same parity gate applies: any divergence
fails the run.
```powershell
# Use the installed "ODBC Driver 18 for SQL Server" registration as the reference
.\run_e2e.ps1 -CompareWithMsodbcsql

# Point at a specific reference driver
.\run_e2e.ps1 -CompareWithMsodbcsql -MsodbcsqlDll 'C:\path\to\msodbcsql18.dll'
```

Install the reference driver with:

```powershell
winget install --id Microsoft.msodbcsql.18 --version 18.6.2.1 --exact
```

CI runs this comparison on the Windows x64 PR build (the leg with a local SQL
Server), installing the same pinned version before the suite. The version is
set once via the `msodbcsqlVersion` pipeline variable (in
`.pipeline/validation-pipeline*.yml`) and consumed on Windows by
`.pipeline/scripts/install-msodbcsql.ps1` and on Linux by
`.pipeline/scripts/containerized-odbc-e2e.sh`.

When `ODBC_TEST_SERVER` is unset, a dev SQL Server on `localhost:1433` is
auto-detected — the password is taken from `ODBC_TEST_PWD`, then `SQL_PASSWORD`,
then `SQL_PASSWORD=` in `mssql-tds\.env`. With a password, `ODBC_TEST_UID`
defaults to `sa`. Without one, an unset `ODBC_TEST_UID` stays unset and the
fixture uses integrated auth; a `ODBC_TEST_UID` you set yourself is kept, and
the script warns that the fixture will try SQL auth with an empty password.
This matches `run_e2e.sh`.

`run_e2e.ps1 -Coverage` builds the Rust driver with LLVM source-based
instrumentation so the driver code exercised by the C++ tests — which load the
DLL through the Windows Driver Manager as separate processes — is measured. It
writes a Cobertura report for `mssql-tds` + `mssql-odbc` (the cdylib statically
links `mssql-tds`, so both are covered).

```powershell
# Report to the default path: <repo>\target\cobertura-odbc-e2e.xml
.\run_e2e.ps1 -Coverage

# Custom output path
.\run_e2e.ps1 -Coverage -CoverageOutput 'C:\tmp\odbc-e2e.xml'
```

This uses the same mechanism as `run_e2e.sh --coverage`: everything runs through
`cargo llvm-cov` (`show-env` to instrument the build, `report` to emit the
report), so the LLVM version that reads the `.profraw` always matches the rustc
that produced the instrumented DLL. In CI, the Windows x64 PR build runs the
suite with `-Coverage`, publishes the report as `CoberturaCoverageOdbcE2E_Windows`,
and the Merge Coverage stage unions it into the merged report behind the PR coverage comment.

Both scripts:
1. Build the Rust cdylib from `mssql-odbc/` (`cargo build --features e2e-test-client-code-page` for debug, or `cargo rustc --release --lib --crate-type cdylib --features e2e-test-client-code-page` for release with full LTO)
2. Register the driver with the platform's ODBC Driver Manager
3. Configure and build the gtest executables via CMake
4. Run all tests via CTest
5. Clean up the driver registration on exit (even on failure)

## Driver Registration

The test fixture does **not** register the driver — that is handled externally
by the run scripts or by manual setup. This matches how the C++ msodbcsql LTM
infrastructure works (`runtests.c`).

### How the scripts register the driver

- **Linux / macOS (`run_e2e.sh`)**: Creates a temp directory with an
  `odbcinst.ini` file registering the Rust driver as
  `[ODBC Driver 18 for SQL Server (Rust)]`, and sets `ODBCSYSINI` to point at
  it. The env var is scoped to the script process, so the parent shell is never
  affected. A `trap cleanup EXIT` ensures the temp directory is removed even on
  failure. With `--compare-with-msodbcsql`, the same file also gets a copy of
  the msodbcsql section from `--msodbcsql-ini`. Both registrations set
  `Threading=1`, so unixODBC locks each handle for a call as the Windows
  Driver Manager does, except `SQLCancel`, which it locks only at level 3. At
  the unixODBC default of 0, the `/SharedStmt` variants crash inside
  `libodbc` with either driver. Level 1 narrows but does not close that race in
  released unixODBC ([#243](https://github.com/lurcher/unixODBC/issues/243),
  fixed by [lurcher/unixODBC#244](https://github.com/lurcher/unixODBC/pull/244)
  but not yet released). Until the pipelines test against a unixODBC build with
  the fix ([AB#49575](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/49575)),
  all Unix runner profiles skip `/SharedStmt` for both drivers. Linux and
  macOS build the `<name>_mt` entries only with `ODBC_E2E_CONCURRENT=ON`, set
  in the environment at configure time or as `-DODBC_E2E_CONCURRENT=ON` (the
  stress profiles set it), so Unix PR runs have none; Windows PR runs only
  `/SharedDbc`. Single-threaded tests and `/CrossThread`, `/SharedEnv`, and
  `/SharedDbc` remain enabled in the stress profiles. This temporarily removes
  same-statement diagnostic-observer coverage on unixODBC. Set
  `MSSQL_ODBC_MT_SKIP_MODES=none` (with `ODBC_E2E_CONCURRENT=ON`) when
  validating a patched Driver Manager.
  Separately,
  the `/SharedStmt` variants of
  `GetDataLiveTest.DefaultTargetStreamsAVarcharMaxAcrossChunks` and
  `GetDataLiveTest.RunUniqueValuesSurviveEveryRetrievalPath` are unregistered
  on non-Windows platforms; their other variants and all Windows coverage
  remain enabled.

- **Windows (`run_e2e.ps1`)**: Writes `Driver` and `Setup` values under
  `HKLM\Software\ODBC\ODBCINST.INI\ODBC Driver 18 for SQL Server (Rust)`, so an
  installed msodbcsql18 registration is left untouched. Any pre-existing values
  under that key are saved beforehand and restored in a `try/finally` block.
  Only `-MsodbcsqlDll` temporarily repoints the reference registration, and it
  too is restored on exit.

### Manual registration (without the scripts)

If you prefer not to use the scripts, register the driver yourself. You can use
either name — the canonical `ODBC Driver 18 for SQL Server` (the default when
`ODBC_TEST_DRIVER` is unset), or a distinct name such as
`ODBC Driver 18 for SQL Server (Rust)` if you want it installed alongside
msodbcsql18. With a distinct name, set `ODBC_TEST_DRIVER` to match before
running the tests.

- **Linux / macOS**: Either add an entry to `/etc/odbcinst.ini`, or create
  your own `odbcinst.ini` in any directory and set `ODBCSYSINI` env var to that
  directory before running the tests.

- **Windows**: Add the following registry values (requires Administrator),
  substituting your chosen driver name for `<driver name>`:
  ```
  HKLM\Software\ODBC\ODBCINST.INI\<driver name>
      Driver = <path to mssqlodbc.dll>
      Setup  = <path to mssqlodbc.dll>

  HKLM\Software\ODBC\ODBCINST.INI\ODBC Drivers
      <driver name> = Installed
  ```

## Manual Build

### Linux

Register the driver first (see [Driver Registration](#driver-registration)),
then:

```bash
cd mssql-odbc && cargo build --features e2e-test-client-code-page
cd tests/e2e
cmake -S . -B build -DCMAKE_BUILD_TYPE=Debug
cmake --build build -j$(nproc)
cd build && ctest --output-on-failure
```

### Windows (VS 2022)

Register the driver first (see [Driver Registration](#driver-registration)),
then:

```cmd
cd mssql-odbc && cargo build --features e2e-test-client-code-page
cd tests\e2e
cmake -S . -B build -G "Visual Studio 17 2022" -A x64 -DODBC_E2E_FORCE_UNICODE=ON
cmake --build build --config Debug
cd build && ctest --output-on-failure -C Debug
```

For a manual e2e release driver build with full LTO, replace
`cargo build --features e2e-test-client-code-page` above with
`cargo rustc --release --lib --crate-type cdylib --features e2e-test-client-code-page`
(shipped release builds omit `--features e2e-test-client-code-page`) and, on
Linux/macOS, configure CMake with `-DODBC_E2E_RELEASE_DRIVER=ON`.

## Running Connected Tests

Tests that require a live SQL Server **fail** when no connection is configured,
so an unconfigured environment is surfaced instead of silently passing. Set
environment variables to enable them:

### Auto-detection

When `ODBC_TEST_SERVER` is not set, `run_e2e.sh` probes `localhost:1433`. If a
SQL Server is listening, it auto-configures `ODBC_TEST_SERVER=localhost` and
resolves the password from `ODBC_TEST_PWD`, `SQL_PASSWORD`, or `mssql-tds/.env`
(in that order). If a password is found, `ODBC_TEST_UID` defaults to `sa`.
Otherwise an unset `ODBC_TEST_UID` stays unset and the fixture uses integrated
auth; a `ODBC_TEST_UID` you set yourself is kept, with a warning that the
fixture will try SQL auth with an empty password.

To bring up a local SQL Server in Docker:

```bash
./dev/dev-launchsql.sh
```

### Manual configuration

| Variable | Required? | Default | Description |
|---|---|---|---|
| `ODBC_TEST_SERVER` | Yes (for connected tests) | *(none)* | SQL Server hostname or `host,port` |
| `ODBC_TEST_UID` | Yes (for SQL auth) | *(none)* | SQL login username (e.g. `sa`) |
| `ODBC_TEST_PWD` | Yes (for SQL auth) | *(none)* | SQL login password |
| `ODBC_TEST_DATABASE` | No | `tempdb` | Database to connect to |
| `ODBC_TEST_DRIVER` | No | `ODBC Driver 18 for SQL Server` | ODBC driver name (the run scripts set this per leg) |
| `ODBC_TEST_DSN` | No | *(none)* | Pre-configured DSN (overrides server/driver) |
| `ODBC_TEST_CONNSTR` | No | *(none)* | Full connection string (overrides all above) |
| `ODBC_TEST_TRUST_CERT` | No | `Yes` | Trust server certificate (`Yes`/`No`) |

`AttributesTest.AttachDbFileNameAttributeOutranksTheKeyword` requires generated
DSN-less settings and a login in `sysadmin` or `dbcreator`. It creates a uniquely
named database, detaches and reattaches its server-side MDF, verifies the data,
and drops the database on cleanup. No external MDF fixture is required.

## Writing a New Test

### 1. Create the test source file

```cpp
// tests/my_feature_test.cpp
#include "odbc_test_fixture.h"

TEST_F(ODBCTest, MyFeatureWorks) {
    SQLHDBC hdbc = SQL_NULL_HDBC;
    SQLRETURN rc = SQLAllocHandle(SQL_HANDLE_DBC, env_, &hdbc);
    ASSERT_SQL_OK(rc, SQL_HANDLE_DBC, hdbc);
    // ... test logic ...
    SQLFreeHandle(SQL_HANDLE_DBC, hdbc);
}
```

### 2. Register it in CMakeLists.txt

```cmake
add_odbc_test(my_feature_test  tests/my_feature_test.cpp)
```

### 3. Build and run

```bash
cmake --build build && ctest --test-dir build --output-on-failure
```

### 4. Write it with `ODBC_TEST_F` so it also runs multithreaded

Write new behavioral tests with `ODBC_TEST_F` instead of `TEST_F` (include
`odbc_concurrent_test.h`). The body is unchanged; the macro registers the
single-threaded test plus `/CrossThread`, `/SharedEnv`, and `/SharedStmt`
variants that run it across threads. `ODBC_TEST_F_MODES(..., odbc_concurrency::kAllModes)`
adds `/SharedDbc`. Use `Worker()`, `Iteration()`, and `WorkerToken()` for
values that must differ per run.

Keep `TEST_F`, or pick the safe modes with `ODBC_TEST_F_MODES`, only when the
test:

- changes ENV, pooling, or other process-wide state;
- tests connect, disconnect, or driver loading;
- creates fixed-name permanent objects;
- frees or replaces `stmt_` or `dbc_` in the body; or
- relies on `HasFatalFailure()` (concurrent workers capture failures per
  thread, so it cannot see them).

A fixture whose `SetUp()` does not `Connect()` — an ENV-only fixture such as
`smoke_test.cpp`'s `ODBCTest` — has no statement for `/SharedStmt` observers to
read, so leave that mode out:
`ODBC_TEST_F_MODES(Fixture, Name, odbc_concurrency::kSingle | odbc_concurrency::kCrossThread | odbc_concurrency::kSharedEnv)`.
Registering it anyway fails the variant with that advice rather than hanging.

The rule and the `/SharedDbc` conditions are in
`.github/instructions/mssql-odbc.instructions.md` §10.

CMake registers such an executable as two ctest entries: `<name>` runs the
single-threaded tests and `<name>_mt` (label `mt`) the concurrent variants, so
a concurrency failure never hides a parity verdict. Nothing to add in
`CMakeLists.txt`; reconfigure after converting a file. Both entries pass
`--gtest_filter`, which overrides a `GTEST_FILTER` environment variable.
Scenarios with no single-threaded form, such as `handle_lifecycle_test`, live
in `tests/multithreaded_tests/` and register with `add_odbc_mt_only_test`,
which creates only the `<name>_mt` entry, labelled `mt_weekly`: only the weekly
profile runs it.

```bash
ctest --test-dir build -L mt                            # every concurrent variant, 2 x 1
./run_e2e.sh --mt-profile=weekly                        # 16 x 25, only <name>_mt, gdb stacks
```

```powershell
.\run_e2e.ps1 -MtProfile weekly -CompareWithMsodbcsql   # 16 x 25, minidumps in build\mt-dumps
```

```bash
# One executable by hand: 8 threads x 20 iterations, only the multithreaded variants
MSSQL_ODBC_MT_THREADS=8 MSSQL_ODBC_MT_ITERS=20 \
  ./build/get_data_test --gtest_filter='*/CrossThread:*/SharedEnv:*/SharedStmt:*/SharedDbc'
```

`MSSQL_ODBC_MT_THREADS` (default 2) is how many threads run at once,
`MSSQL_ODBC_MT_ITERS` (default 1) how many times each runs the body, and
`MSSQL_ODBC_MT_TIMEOUT_SECONDS` (default 300) the hang watchdog, which applies
separately to a multithreaded variant's fixture `SetUp`, its run, and its
`TearDown` (the single-threaded test has none, like `TEST_F`). On a hang the
watchdog writes a minidump on Windows (to `MSSQL_ODBC_MT_DUMP_DIR`, default the
working directory) or aborts elsewhere. It leaves a process
alone when a debugger is attached or when it cannot tell (detection covers
Windows, Linux, and macOS). The profiles, the other `MSSQL_ODBC_MT_*`
settings, and which tests can use which mode are in
[multithreaded-testing-plan.md](../../docs/multithreaded-testing-plan.md).

### Diagnostics gate

`SharedStmt` observers share a writer-preferring diagnostics gate. Idle
cancellation and explicit Driver Manager diagnostic cleanup stop new readers
before waiting for in-flight reads to finish, so a busy observer loop cannot
starve those operations. Observers still overlap outside that cleanup window;
running-command cancellation remains concurrent with the executing call.

The gate exists for two reasons. Released unixODBC (2.3.14 and earlier)
corrupts a statement's diagnostic list when two threads use it
([#243](https://github.com/lurcher/unixODBC/issues/243)). And the Driver
Manager lets `SQLCancel` bypass its per-handle lock, so an idle cancel can
overlap an observer's STMT diagnostic read inside the driver. msodbcsql holds
its statement lock (`csStmt`) for that read and treats a cancel that cannot
take the lock as cancelling work on another thread, so it skips the idle
cursor close and the next command fails with `HY000` "Connection is busy".
Without the gate this fails about 1 run in 8 at the PR size of 2 x 1. The Rust
driver waits for the read and then closes the cursor, but both drivers take
the gate so the parity legs run the same interleavings.

`odbc_diagnostics_mutex_test` checks this gate without a driver or SQL Server:

```powershell
ctest --test-dir build -C Debug -R '^odbc_diagnostics_mutex_test$' --output-on-failure
```

## How It Works

Each test calls standard ODBC C APIs (`SQLAllocHandle`, `SQLDriverConnect`,
etc.) through the Driver Manager, which loads our shared library — the same
code path a real application uses.

## CI: prebuilt artifact flow

### Windows stress jobs

The Windows stress pipeline builds the debug driver and C++ suite once, then
shares that drop across the Fetch, Parameters, Metadata, and Other jobs. Each
execution job keeps its existing stress profile and msodbcsql comparison leg.
Compilation and execution have separate job budgets.

```powershell
pwsh -File .\mssql-odbc\tests\e2e\run_e2e.ps1 -BuildOnly -OutDir C:\artifacts\odbc-e2e
# Download/copy the drop's build\ directory into the consumer's tests\e2e\.
.\mssql-odbc\tests\e2e\run_e2e.ps1 -SkipBuild -MtProfile weekly -CompareWithMsodbcsql
```

`-BuildOnly` requires PowerShell 7 or later (`pwsh`) and rejects Windows
PowerShell 5.1 before starting a build. Relative `-OutDir` paths resolve against
the current PowerShell location. `-BuildOnly -Release` is rejected: the drop
requires a debug driver with symbols.

`-BuildJobs N` bounds parallel C++ build processes. The stress producer selects
the smaller of four and the logical CPU count. Windows PR validation builds with
every logical CPU because compilation does not compete with test SQL traffic,
and bounds `-TestJobs` separately; other runner invocations retain the serial
default of one. Measure build duration and memory use before increasing a limit.

`-TestJobs N` bounds parallel CTest entries within each driver leg, independently
of the threads inside an `_mt` entry. The Rust and msodbcsql legs remain
sequential, preserving coverage and parity reporting. CTest resource locks keep
an executable's single-threaded and `_mt` entries from overlapping. The
`col_attribute_test` entries run exclusively because alias-type name lookups can
deadlock with concurrent schema changes. Keep shared-resource restrictions in
`CMakeLists.txt`, not runner-specific filters, so retries and manual CTest runs
honor them too. The longest `_mt` entries carry CTest `COST` hints so fresh
agents, which have no cost history, start them first instead of leaving them as
the tail of a parallel run.

`run_e2e.sh --test-jobs=N` applies the same per-leg bound on Linux and macOS
(default 1). PR validation uses the smaller of four and the CPU count for the
macOS leg and the x64 Linux parity leg; Windows ARM passes the same bound to
`-TestJobs`. Linux ARM and the distro test matrices stay serial because they
share remote SQL hosts across concurrent jobs.

The drop includes the driver, test binaries, and PDBs. Its generated CTest
registration resolves executable paths relative to the downloaded drop, so
consumer checkout paths may differ from the producer's. No CMake cache, object
files, or compiler installation is needed for `-SkipBuild`; CTest,
the runtime dependencies, and administrator privileges for
driver registration are still required. `-BuildOnly` does not register drivers
or require SQL Server. `-SkipBuild` cannot be combined with `-Coverage` or
`-Release`; the prebuilt drop determines the driver build.

The producer publishes an attempt-scoped artifact name and passes that name
to consumers through a job output, so retrying the build does not collide with
an earlier attempt's drop.

### Linux distro jobs

CI (the main-branch pipeline) does not rebuild the driver in every distro. It
splits the flow into a build half and a run half so a single set of binaries can
be exercised on many Linux versions:

- **`build_e2e.sh [--release] [--out=DIR]`** — builds the Rust driver and the
  C++ gtest binaries, then stages `build/` (with `mssqlodbc.so` copied
  inside) into `DIR`. That directory is published as a pipeline artifact.
- **`run_e2e.sh --skip-build [--driver=PATH]`** — skips all compilation. It
  restores the prebuilt `build/` tree, auto-resolves the driver from
  `build/mssqlodbc.so` (or `--driver`), registers it, and reruns the
  prebuilt binaries via CTest.

`CTestTestfile.cmake` bakes **absolute** paths to the test executables, so the
consumer must place `build/` back at the *same* absolute path it was built at.
In CI both the build and test jobs mount the repo at `/workspace`, so the paths
line up.

Binaries are libc/OpenSSL specific, so CI builds three tracks and reuses each
across matching distros:

| Track | Build base | Reused on |
|---|---|---|
| glibc modern (x64, arm64) | Ubuntu 22.04 (glibc 2.35, OpenSSL 3) | Debian bookworm, Ubuntu 22.04/24.04, Azure Linux 3 |
| musl (x64, arm64) | Alpine 3.18 (musl, OpenSSL 3) | Alpine 3.18, 3.21 |
| glibc 2.28 (x64) | manylinux_2_28 / AlmaLinux 8 (OpenSSL 1.1) | RHEL 8 / UBI 8 |

A glibc-2.35 binary may fail to load on older glibc (e.g. RHEL 8's 2.28), and an
OpenSSL 3 binary won't find `libssl.so.1.1`, which is why the glibc-2.28 track
exists as a separate build.
