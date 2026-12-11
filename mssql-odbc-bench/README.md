# Standalone ODBC fetch benchmarks

This C++17 harness calls the platform ODBC Driver Manager (`odbc32` on Windows,
unixODBC on Linux). The selected registered driver is loaded by the Driver
Manager; the harness never links to the Rust driver.

## Prerequisites

- CMake 3.20+ and a C++17 compiler
- Windows SDK ODBC headers, or the unixODBC runtime and development package
- Git and network access while CMake fetches pinned Google Benchmark v1.9.1
- SQL Server 2022+ with database compatibility level 160 (`GENERATE_SERIES`)
- Permission to create and drop tables in the configured database

## Environment

| Variable | Default/fallback | Purpose |
|---|---|---|
| `ODBC_BENCH_DRIVER` | required | Registered ODBC driver name |
| `ODBC_BENCH_SERVER` | `SQL_SERVER`, then required | Server name/address |
| `ODBC_BENCH_DATABASE` | `tempdb` | Shared benchmark database |
| `ODBC_BENCH_UID` | `sa` | SQL login |
| `ODBC_BENCH_PWD` | `SQL_PASSWORD`, then required | SQL login password |
| `ODBC_BENCH_TRUST_CERT` | `Yes` | `TrustServerCertificate` value |
| `ODBC_BENCH_ENCRYPT` | `Mandatory` | `Encrypt` value |
| `ODBC_BENCH_PACKET_SIZE` | `16192` | Cross-platform encrypted-lab value honored exactly by Microsoft ODBC 18.6.2.1 and both Rust builds; set through both ODBC attribute and connection keyword, then read back |
| `ODBC_BENCH_PACKET_SIZE_KEYWORD` | `PacketSize` | `PacketSize` or Microsoft driver spelling `Packet Size` |
| `ODBC_BENCH_SCENARIO` | all | Run only `narrow`, `wide`, `rowset`, `varwidth`, `getdata`, `write`, `pywrite`, `latency`, `params`, `lobwrite`, `cursorfetch`, `orm`, or `connect` |
| `ODBC_BENCH_WRITE_MODE` | `parameter_array` | Use one parameter-array execute, or `sequential` for a driver without array support. Applies to `write` only; `pywrite` always uses one parameter-array execute |
| `ODBC_BENCH_CALLS` | catalog size | Override calls/operations per `latency`, `params`, `lobwrite`, `cursorfetch`, `orm`, and `connect` sample (1-1000000) for short local runs; the perf lab leaves it unset |

Missing required values, connection errors, absent/invalid tables, ODBC
warnings during retrieval, and correctness failures make the process fail.
There is no disconnected or skipped workload mode. An unknown scenario is
rejected at startup rather than producing an empty result file.

## Build

Linux:

```bash
cmake -S mssql-odbc-bench -B mssql-odbc-bench/build -DCMAKE_BUILD_TYPE=Release
cmake --build mssql-odbc-bench/build --parallel
```

Windows (Developer PowerShell):

```powershell
cmake -S mssql-odbc-bench -B mssql-odbc-bench\build -G "Visual Studio 17 2022" -A x64
cmake --build mssql-odbc-bench\build --config Release
```

The build also produces `mssql_odbc_bench_tests`, which checks the harness's
SQL Server CPU accounting without a server. The binding benchmark job runs it on
pull requests before its ODBC smoke.

## Set up, run, and clean up

Set the environment once, then create the benchmark tables:

```bash
./mssql-odbc-bench/build/mssql_odbc_bench_admin setup
```

```powershell
.\mssql-odbc-bench\build\Release\mssql_odbc_bench_admin.exe setup
```

Run a driver leg with standard Google Benchmark JSON output:

```bash
./mssql-odbc-bench/build/mssql_odbc_bench \
  --benchmark_repetitions=10 \
  --benchmark_out=candidate.json \
  --benchmark_out_format=json
```

```powershell
.\mssql-odbc-bench\build\Release\mssql_odbc_bench.exe `
  --benchmark_repetitions=10 `
  --benchmark_out=candidate.json `
  --benchmark_out_format=json
```

Change only `ODBC_BENCH_DRIVER` and the output path for other driver legs. Every
leg reads the same tables:

- `dbo.mssql_odbc_bench_fixed_2m_c15`
- `dbo.mssql_odbc_bench_fixed_40k_c600`
- `dbo.mssql_odbc_bench_fixed_100k_c15`
- `dbo.mssql_odbc_bench_fixed_200k_c15`
- `dbo.mssql_odbc_bench_varwidth_100k_c7`
- `dbo.mssql_odbc_bench_lobmax_10k_c3`
- `dbo.mssql_odbc_bench_mixedlob_200k_c16`
- `dbo.mssql_odbc_bench_variant_20k_c4`
- `dbo.mssql_odbc_bench_param_array`
- `dbo.mssql_odbc_bench_pyshape_c3`
- `dbo.mssql_odbc_bench_pyshape_c10`

`mssql_odbc_bench_admin print-sql` prints the exact DDL, generator, and
projection SQL for the whole catalog without connecting, which is the offline way
to review or replay what setup sends.

After both legs:

```bash
./mssql-odbc-bench/build/mssql_odbc_bench_admin cleanup
```

```powershell
.\mssql-odbc-bench\build\Release\mssql_odbc_bench_admin.exe cleanup
```

## Workloads

Twenty-nine measurements, all of them C++ calls into the driver: sixteen over
eleven tables, two `latency` ones that need no table, eight `params`/
`lobwrite`/`cursorfetch` ones, three of them on temporary tables of the
measuring connection, two `orm` ones (one on a temporary table), and one
`connect` one.
Every id encodes the data shape, the row and column counts, and the access shape,
and is identical on all three driver legs. The shapes are drawn from what
`mssql-python` asks a driver to do; nothing here runs Python.

The `fixed_40k_c600`, `fixed_200k_c15`, `lobmax_10k_c3`, and `mixedlob_200k_c16`
tables are sized so one sample takes roughly a second on mssql-odbc. Same-commit
runs with 100-300 ms samples drifted 5-13% between runs, wider than the 5%
regression gate.

### `narrow` and `wide` — bound fetch at the fetchall cadence

- `fetch/narrow_2m_c15_fixed/bound_rowset_1000`: 2,000,000 rows, one 15-column
  pattern.
- `fetch/wide_40k_c600_fixed/bound_rowset_1000`: 40,000 rows, 40 repeats of the
  same pattern.

The pattern is `BIT`, `TINYINT`, `SMALLINT`, `INT`, `BIGINT`, `REAL`,
`FLOAT(53)`, `DECIMAL(18,4)`, `DATE`, `TIME(7)`, `DATETIME2(7)`,
`DATETIMEOFFSET(7)`, `UNIQUEIDENTIFIER`, `CHAR(8)`, `NCHAR(8)`. Every column is
fixed-length and `NOT NULL`; the generated wide row is below SQL Server's
8,060-byte limit.

### `rowset` — the rowset sizes a consumer actually asks for

The row-array sizes are 1, 64, and 1000 rather than a round 1024, because those
are the cadences `mssql-python` produces: `Cursor.arraysize` defaults to **1**, so
an unconfigured `fetchmany()` binds a one-row rowset; applications that raise it
land in the tens; and `fetchall()` caps its computed batch at **1000**
(`FetchAll_wrap` in `ddbc_bindings.cpp`).

- `fetch/rowset_100k_c15_fixed/bound_rowset_1`
- `fetch/rowset_100k_c15_fixed/bound_rowset_64`
- `fetch/rowset_100k_c15_fixed/bound_rowset_1000`

The same 100,000 rows in all three, so only the cadence differs. Increasing the
shared table to 1,000,000 rows did not materially improve confirmation
variability and added about four minutes to each run, so the smaller table is
retained.

`fetchmany()` does not bind once and drain: every call re-describes the columns,
rebinds them, sets the row-array size, fetches one rowset, resets the size to 1,
and unbinds. Two workloads model that complete lifecycle:

- `fetch/rowset_100k_c15_fixed/bind_cycle_rowset_64` — same table and cadence as
  `bound_rowset_64`, so the pair isolates the per-call bind/unbind cost.
- `fetch/rowset_200k_c15_fixed/bind_cycle_rowset_1` — the default `arraysize`, one
  full lifecycle per row. It reads a separate 200,000-row table, sized for this
  shape's dozens of ODBC calls per row.

### `varwidth` — nullable inline variable width

- `fetch/varwidth_100k_c7_nullable/bound_rowset_1000`
- `fetch/varwidth_100k_c7_nullable/bound_rowset_64`

An `INT` identity plus `VARCHAR(64|256|1024)` and `NVARCHAR(64|256|1024)`, all
nullable. Length varies per row (`1 + row_id % max`), and each column goes NULL
on a different one row in seven, so per-column indicators are checked rather than
assumed. Kept deliberately separate from `MAX`/PLP: inline variable width is a
bound-buffer path, PLP is not.

**No `VARBINARY` column.** The current driver supports binary delivery and
binary-to-character hex conversion. This workload retains its original column
set for historical comparability; it does not measure binary delivery.

### `getdata` — row-at-a-time `SQLGetData`

A LOB or `sql_variant` column makes `mssql-python` abandon bound fetching for the
**whole** result and read every column of every row with `SQLGetData`, so these
four measure that path.

- `getdata/rowwise_200k_c15_fixed/inline_values` — ordinary fixed inline values
  read one cell at a time. Same columns as `bound_rowset_1`, so the pair
  separates the call shape from the cadence.
- `getdata/rowwise_10k_c3_lob_max/chunked_8192` — `NVARCHAR(MAX)` of 9,000-9,999
  characters and `VARCHAR(MAX)` of 20,000-20,999 bytes. Both are past one
  8192-byte chunk, so each non-NULL value needs at least three calls total (the
  initial call plus two continuations); conversion may produce shorter chunks and
  require more calls. Preflight fails the run if a value arrives in fewer, because
  then the loop under test never ran.
  Payload is read up to the first NUL character in each chunk, not inferred from
  the remaining-length indicator or unused buffer contents. The generated text
  contains no embedded NULs.
- `getdata/rowwise_200k_c16_mixed_lob/whole_result_rowwise` — the 15-column fixed
  pattern plus one *small* `NVARCHAR(MAX)`. The payload is tiny on purpose: what
  this measures is one PLP column moving all sixteen onto the row-at-a-time path.
- `getdata/rowwise_20k_c4_variant/probe_colattribute` — `sql_variant` columns read
  through the exact sequence `mssql-python` uses: a zero-length `SQL_C_BINARY`
  probe, then `SQLColAttribute(SQL_CA_SS_VARIANT_TYPE)`, then the typed read. One
  variant column is nullable so the probe's `SQL_NULL_DATA` arm is exercised too.

  The probe passes a valid pointer with `BufferLength` 0 rather than `NULL`.
  `mssql-python` passes `NULL` and gets away with it because it `dlopen`s the
  driver and calls its exports directly; this harness goes through the Driver
  Manager, which rejects a `NULL` target with `HY009` before the driver sees the
  call. Both drivers treat the two forms identically.

  The exact numerics are not among the base types measured, but no longer for a
  parity reason: since AB#47702 both drivers answer `SQL_C_NUMERIC` for
  decimal/money variants, which the harness folds onto `SQL_C_CHAR` on either
  driver. The column set is unchanged so existing baselines stay comparable.

### `write` — 2,000-row parameter-array insert

- `write/insert_2000_c3/executemany`

The workload prepares one three-parameter `INSERT` and writes 2,000 rows of
`INT`, `NVARCHAR(15)`, and `BIGINT` values. `parameter_array` mode binds the
three buffers column-wise and performs one `SQLExecute`; `sequential` mode
executes the same prepared statement once per row. The timed region contains
only the execute calls. Autocommit is disabled to match `mssql-python`'s default;
the single commit, setup, prepare, binding, validation, and truncation are
outside the timed region.

Preflight and every sample verify `SQLRowCount`, all parameter status entries,
`SQL_ATTR_PARAMS_PROCESSED_PTR`, row count, numeric sums, and total text length.
The dedicated perf runners use parameter arrays for the candidate and pinned
msodbcsql legs, and select the explicitly reported sequential mode for the
pinned Rust baseline; the result is a sequential-baseline comparison, not a
claim that the pinned baseline executed a parameter array.

### `pywrite` — `mssql-python` `executemany` shape

- `write/insert_1000_rows_c3_33kb/prepare_bind_execute`
- `write/insert_1000_rows_c10_128kb/prepare_bind_execute`

Each sample replays one `mssql-python` `Cursor.executemany` call on a 1,000-row
batch, with the ODBC calls and bindings of `cursor.py` and `BindParameterArray`
in `ddbc_bindings.cpp`. Unlike `write`, which binds `INT`, `NVARCHAR` as
`SQL_C_WCHAR`, and `BIGINT`, `mssql-python` narrows each integer column to the
smallest type that fits and binds ASCII `str` and money-range `Decimal` as
`SQL_C_CHAR` → `SQL_VARCHAR`, a different driver encode path.

| Column | Python value | C type → SQL type (size, digits) |
|---|---|---|
| `id` 1..1000 | `int` | `SQL_C_SHORT` → `SQL_SMALLINT` (5, 0) |
| `qty` 0..99 (c10) | `int` | `SQL_C_TINYINT` → `SQL_TINYINT` (3, 0) |
| `ref` 100000.. (c10) | `int` | `SQL_C_LONG` → `SQL_INTEGER` (10, 0), `BufferLength` 0 |
| `name`, and `city`, `note` (c10) | ASCII `str` | `SQL_C_CHAR` → `SQL_VARCHAR` (longest value, 0), byte-length indicator |
| `created`, and `updated` (c10) | naive `datetime` | `SQL_C_TYPE_TIMESTAMP` → `SQL_TYPE_TIMESTAMP` (26, 6) |
| `price`, `total` (c10) | money-range `Decimal` | `SQL_C_CHAR` → `SQL_VARCHAR` (longest `format(d, "f")`, 0) |

The timed region is the whole call: `SQLFreeHandle` of the previous call's
statement and `SQLAllocHandle` (`_reset_cursor`), `SQLPrepareW`, one column-wise
`SQLBindParameter` per column, `SQLSetStmtAttrW(SQL_ATTR_PARAMSET_SIZE)`, one
`SQLExecute`, `SQLGetDiagRecW`, `SQLRowCount`, `SQLNumResultCols`, and `SQLRowCount`
again. The wide entry points are called explicitly, as `mssql-python` does, on
every platform.
`execute_ms` reports `SQLExecute` alone. As in `mssql-python`, no status array,
processed pointer, or bind type is set, and every call binds different buffer
addresses. Autocommit is off. Truncation, commit, and validation are untimed;
Python-side type detection and conversion are not measured.

`ODBC_BENCH_WRITE_MODE` does not apply, so every driver leg, including the
pinned baseline, runs this sequence. Preflight and every sample check the row
and result-column counts and the absence of diagnostics, then read the written
rows back in `id` order and compare every cell with the value generated for that
row: integers, exact text, decimals scaled by 10,000, and datetimes as
microseconds from 2026-01-01. A value attached to the wrong row fails the run.

### `latency` — small calls where per-call overhead is the cost

One row, one `INT` column, one held connection: what an application pays per
statement when payload is negligible. Each sample is a fixed batch of complete
call cycles, so microsecond differences add up to a wall time the comparator
can resolve; `us_per_call` in the JSON is the per-call figure.

- `latency/exec_direct_select1` — 5,000 × `SQLExecDirectW("SELECT 1")`,
  `SQLFetch`, `SQLCloseCursor`.
- `latency/exec_direct_16k_text` — 2,000 × the `exec_direct_select1` cycle with
  `SELECT 1` padded by a block comment to 16,384 UTF-16 characters, so
  client-side statement-text scanning and conversion dominate while the server
  does no extra work.

Statement text goes through the W entry points on Linux too, matching
`mssql-python`. Each workload uses its own statement handle, so the column
binding persists across samples as it does in an application. Every call checks
the fetched value and indicator. The prepare-once, execute-with-a-new-value shape
is `param/bind_1_int_4b/execute_fetchone`.
Preflight checks the result shape (one `INT` column, exactly one row) and then
runs 500 untimed, validated warm-up calls.

These are microsecond-scale on a shared lab VM, and the regression gate covers
every benchmark. Measure their run-to-run noise on `main` before relying on them
to gate.

### `params`, `lobwrite`, `cursorfetch` — `mssql-python` performance workloads

Each benchmark replays one workload of the `mssql-python` performance suite
(`performance/workloads.py` and `performance/scenarios/odbc_path_workloads.py`)
as the ODBC calls `cursor.py` and `ddbc_bindings.cpp` (mssql-python `239f79fd`)
make for it, on one statement handle per benchmark, so mssql-odbc can be
compared with msodbcsql18 on that suite without Python in the measurement.

Each id names what is bound, streamed, or fetched, and the payload one operation
moves, rounded (`4b` … `63kb` … `1mb`), so small-call and bulk-data costs read
apart at a glance. That size is what `logical_bytes` reports per operation:
bound parameter buffer bytes, streamed bytes, or the SQL Server storage size of
fetched values, not TDS bytes on the wire.

| Benchmark | `mssql-python` workload | One operation |
|---|---|---|
| `param/bind_1_int_4b/execute_fetchone` | `query_scalar` | `SELECT CAST(? AS INT)` with the next `int`, `fetchone` |
| `param/bind_{100,1000}_int_{400b,4kb}/execute_fetchone` | `param_count_int_{100,1000}` | `SELECT SUM(v) FROM (VALUES (?), ...)` with 100/1,000 `int` markers, `fetchone` |
| `param/bind_100_nvarchar20_4kb/execute_fetchone` | `param_count_nvarchar_100` | 100 20-character ASCII `str` markers, `SUM(LEN(v))`, `fetchone` |
| `param/bind_10_mixed_types_100b/execute_fetchone` | `param_types_mixed_10` | `int`, big `int`, `float`, `Decimal`, non-ASCII `str`, `bytes`, `bool`, `datetime`, `date`, `None`; `fetchone` of all ten |
| `write/stream_varbinary_1mb/insert_putdata` | `insert_lob_varbinary_1mb` | `INSERT` of one `bytes` value streamed with `SQLParamData`/`SQLPutData` |
| `write/stream_nvarchar_1mb/insert_putdata` | `insert_lob_nvarchar_1mb` | the same with a 1 MiB (UTF-16) ASCII `str` |
| `fetch/mixed_1k_rows_c4_63kb/fetchmany_100` | `fetchmany_mixed_1000_batch100` | `SELECT` of 1,000 `INT`/`DECIMAL(18,4)`/`NVARCHAR(100)`/`VARBINARY(64)` rows, `fetchmany(100)` until empty |

The replayed sequence, per Python call:

- **`execute`**: `SQLFreeStmt(SQL_CLOSE)` and
  `SQLSetStmtAttrW(SQL_ATTR_PARAMSET_SIZE, 1)`; the forward-only, read-only
  cursor attributes once per handle. Without parameters,
  `SQLFreeStmt(SQL_RESET_PARAMS)` if an earlier execute left parameters bound,
  then `SQLExecDirectW`. With parameters, `SQL_RESET_PARAMS` and `SQLPrepareW`
  only when the text differs from the previous execute, then one
  `SQLBindParameter` per parameter to freshly addressed buffers (after a
  `SQL_RESET_PARAMS` when a binding's types changed), and `SQLExecute` with the
  `SQLParamData`/`SQLPutData` loop in 8,192-byte chunks. Then `SQLRowCount`,
  `SQLNumResultCols`, and `SQLDescribeColW` per column, plus a second
  `SQLRowCount` when there is no result set.
- **Parameter binding**: Python type detection's choices. `int` is the narrowest
  of `SQL_TINYINT`/`SQL_SMALLINT`/`SQL_INTEGER`/`SQL_BIGINT`; `str` is always
  `SQL_C_WCHAR`, declared `SQL_VARCHAR` when ASCII and `SQL_WVARCHAR` otherwise;
  `str` above 4,000 UTF-16 units and `bytes` above 8,000 bytes stream with
  column size 0; `Decimal` is `SQL_C_NUMERIC` plus four `SQLSetDescFieldW` calls
  on the APD; `None` is `SQL_C_DEFAULT`, typed by `SQLDescribeParam` once per
  prepare, falling back to `VARCHAR(1)`.
- **`fetchone`**: `SQLFetch`, `SQLNumResultCols`, then per column
  `SQLDescribeColW` and one `SQLGetData` with the C type and buffer `GetRowData`
  picks.
- **`fetchmany`**: the result described once; per call, column-wise
  `SQLBindCol` into newly allocated arrays, `SQL_ATTR_ROW_ARRAY_SIZE` and
  `SQL_ATTR_ROWS_FETCHED_PTR`, one 100-row `SQLFetchScroll`, then both
  attributes reset and `SQLFreeStmt(SQL_UNBIND)`.

As in the Python workloads, the `TRUNCATE` before each LOB insert and the stored
row check after it run on the same cursor but outside the timer, so every insert
re-prepares. Each sample closes the cursor outside the timer, so other
benchmarks can use the connection. Every operation checks its result: fetched
values, the insert's row count and the stored length, and row order and every
indicator for the fetch workload. Preflight additionally compares every fetched
cell with its generator and reads each streamed value back byte for byte, where
the Python suite checks a SHA-256.

Not replayed: Python-side type detection and value conversion. These cost CPU
in `mssql-python` but make no driver call. The `SQLGetDiagFieldW` record count
that `mssql-python` reads on `SQL_NO_DATA` is replayed, and any record found
fails the run.

### `orm`, `connect` — SQLAlchemy and Django on `mssql-python`

Each benchmark replays one SQLAlchemy or Django operation as the ODBC calls
`mssql-python` 1.18 makes for it. The sequences were captured from SQLAlchemy
2.1.9 (`mssql+mssqlpython`) and Django 6.1.3 with mssql-django 2.0.0
(`python_driver="mssql_python"`) through a call-logging proxy driver, and
`mssql-python` issued the same sequence to msodbcsql18 and mssql-odbc. The
replay reuses the `params` cursor model above. Each benchmark is the one where
the listed driver path dominates the timed cost:

| Benchmark | Framework operation | One operation | Path it isolates |
|---|---|---|---|
| `orm/select1_4b/sqlalchemy_checkout_rollback` | pool checkout, `conn.execute(text("SELECT 1")).scalar()`, checkin | new cursor, `SQLExecDirectW("SELECT 1")`, `fetchone`, `SQLFreeHandle`, `SQLEndTran(SQL_ROLLBACK)` | `SQLEndTran` on a manual-commit connection, and the transaction the next statement begins; statement allocate and free per execute |
| `orm/get_by_pk_1_row_c2_8b/django_get` | `World.objects.get(id=...)` | new cursor, `SQLPrepareW` of `SELECT TOP 21 ... WHERE id = ?`, one narrowed `int` key, `SQLExecute`, `fetchmany(100)` until empty, `SQLFreeHandle`; autocommit | prepare per execute, and `SQLFreeHandle` of a prepared statement, which sends `sp_unprepare`; `write/insert_1000_rows_*` also does this, once per 1,000-row array insert |
| `connect/sql_login_tls/connect_close` | `mssql_python.connect()` + `close()` with `pooling(enabled=False)` | `SQLAllocHandle(SQL_HANDLE_DBC)`, `SQL_ATTR_AUTOCOMMIT` off, `SQLDriverConnectW`, two `SQLGetConnectAttrW(SQL_ATTR_AUTOCOMMIT)`, `SQL_ROLLBACK`, `SQLDisconnect`, `SQLFreeHandle` | login, TLS, and disconnect |

A framework cursor close is a bare `SQLFreeHandle`. SQLAlchemy connections run
with autocommit off, as `mssql-python` connects by default, so the rollback is a
real request; Django switches its connection to autocommit. The connect workload
uses the measuring configuration's connection string without the packet-size
keyword and sets no `SQL_ATTR_PACKET_SIZE`, so each driver logs in with its own
default packet size, as a default `mssql_python.connect()` does; preflight logs
the negotiated size. The driver stays loaded because the measuring connection
is open. It replays a physical connect and disconnect,
which `mssql-python` makes only with pooling off or on a pool miss; a pooled
`close()` resets the connection with `SQL_ATTR_RESET_CONNECTION` instead, and
that path is not replayed.

Other common framework operations reach paths that other benchmarks already
time, so they are not repeated here:

- single-row `INSERT` and commit (SQLAlchemy `OUTPUT inserted.id`, Django
  `SCOPE_IDENTITY()`): the prepare, free, and transaction-end paths above. The
  new key comes back as a one-row result set, not an output parameter;
- TechEmpower updates and multi-query gets: repeated gets plus prepared DML;
- TechEmpower fortunes and large result reads: bound rowset fetch
  (`fetchmany_100`, `bound_rowset_1000`);
- insertmanyvalues (pandas `to_sql`, Django `bulk_create`): many text markers
  (`bind_100_nvarchar20_4kb`, `bind_1000_int_4kb`);
- `executemany` and ORM bulk `UPDATE`: one column-wise parameter-array execute
  (`write/insert_1000_rows_*`);
- Django `count()`: the `select1` shape without the rollback.

`World` is a 10,000-row temporary table of the measuring connection. Every get
checks the fetched key and value and that exactly one row came back; every
`SELECT 1` checks its value.

Not replayed: Python-side object construction, SQL compilation, and pool
bookkeeping, and anything SQLAlchemy or Django runs once per process, such as
dialect initialization queries.
## Measurement boundaries

Each Google Benchmark sample is one full result-set retrieval
(`Iterations(1)`), or one fixed batch of calls or operations for `latency` and
the `params`, `lobwrite`, `cursorfetch`, `orm`, and `connect` scenarios.
`--benchmark_repetitions` controls the sample count.
Steady-clock timing starts immediately before `SQLExecDirect` and ends after the
result is exhausted and the row count is checked. What is inside depends on the
access shape:

| Access shape | Inside the timed region |
|---|---|
| `bound_rowset_*` | `SQLExecDirect`, `SQLNumResultCols`, every `SQLDescribeCol`, every `SQLBindCol`, all `SQLFetchScroll` calls |
| `bind_cycle_*` | the same, but describe + bind + row-array set + fetch + row-array reset + `SQLFreeStmt(SQL_UNBIND)` repeated once per rowset |
| `getdata/*` | `SQLExecDirect`, the initial describe, then per row: `SQLFetch`, and per column a `SQLDescribeCol` plus its `SQLGetData` calls (including LOB continuations and the variant probe/`SQLColAttribute` pair) |
| `write/insert_2000_c3/*` | one parameter-array `SQLExecute`, or 2,000 sequential `SQLExecute` calls on the pinned Rust baseline |
| `write/insert_1000_rows_*/*` | the whole `executemany` call: statement free and allocate, prepare, bind, one parameter-array `SQLExecute`, diagnostics, and row/column counts |
| `latency/*` | the whole batch: per call `SQLExecDirectW`, `SQLFetch`, the value check, and `SQLCloseCursor`; no per-phase timestamps |
| `param/*`, `write/stream_*`, `fetch/mixed_*_rows_*` | each operation's `execute` and fetch calls listed above, summed over the sample; the LOB `TRUNCATE` and stored-row check are excluded |
| `orm/*`, `connect/*` | each operation's calls listed above, from the first handle allocation to the transaction end or last handle free, summed over the sample |

The per-cell `SQLDescribeCol` in the row-at-a-time shape is not an accident: it
mirrors `SQLGetData_wrap`, which re-describes every column on every row, so it is
part of the cost the consumer actually pays.

Connection, buffer allocation, statement attributes set before execution, setup,
the untimed full-data preflight, cursor close, and the final unbind are all
outside the boundary. The `metadata_bind_ms` phase counter is omitted entirely
for `bind_cycle_*`, where describe and bind are inside the fetch loop rather
than ahead of it; `fetch_ms` carries that work.

JSON results include rows, cells, logical bytes, `SQLGetData` call count, and
execute, metadata-plus-bind (absent for `bind_cycle_*`), and fetch phase
counters, plus rows/s, cells/s, and logical bytes/s. Logical bytes are the
generator's own byte total, so all three drivers are credited with identical
payload regardless of representation. `latency/*`, `param/*`, `write/stream_*`,
`fetch/mixed_*_rows_*`, and the `orm` and `connect` workloads emit
`calls` and `us_per_call` (per operation) instead of the phase counters.

Every workload also emits SQL Server's CPU over the sample's timed intervals as
two counters:
`server_cpu_seconds`, what the workers of its schedulers used
(`sys.dm_os_schedulers.total_cpu_usage_ms`), to the millisecond; and
`server_process_cpu_seconds`, what every thread of its process used in user and
kernel mode (`sys.dm_os_sys_info`). The second includes the socket I/O the
schedulers do not count, but advances in clock ticks (15.6 ms on Windows), so it
describes only samples far longer than that.
A second connection, with MARS off, reads them where the sample's timing starts
and stops, so untimed work, such as a write's TRUNCATE, commits and validation
query, stays out. A LOB write reads them around each insert, because its
TRUNCATE and check run between inserts. They count all of SQL Server, so they
describe the benchmark only on a server nothing else uses, as on the perf
hosts. They need `VIEW SERVER STATE` and SQL Server 2016 or later; without
them, or after a failed read, the counters are absent and a message on stderr
says why. `server_process_cpu_seconds` is also absent where SQL Server reports
no process CPU. The counters are evidence for the
[MARS gate policy](perf-lab/mars-gate-policy.md), not timings.

Preflight checks all indicators, row identity/coverage, an order-independent
checksum, representative values for every generated type, the exact generated
length of every variable-width and `MAX` value, the LOB continuation count, and
the `sql_variant` probe/type/value sequence.

## Scope

Every measurement here is a C++ call into the mssql-odbc driver through the
platform ODBC Driver Manager. `mssql-python` is referenced only as a workload-shape
reference: it is where the rowset sizes, the bind/unbind cadence, and the
row-at-a-time `SQLGetData` sequences come from. Its own performance — the
interpreter, the pybind11 layer, and the Arrow conversion — is out of scope, and
no Python package is loaded inside any measurement.

The one Python in this lab is reporting tooling: Google Benchmark's `compare.py`
and `.pipeline/scripts/compare-odbc-benchmarks.py`, which run after the
measurements and never touch the driver.

### Comparator tests

The official-tool cross-check uses synthetic timings. From the repository root,
in an activated Python virtual environment (for example, CPython 3.12), run:

```text
python -m pip install --only-binary=:all: -r .pipeline/scripts/requirements-odbc-comparator.txt
python .pipeline/scripts/prepare_odbc_comparator.py
python -m unittest discover -s .pipeline/scripts -p "test_compare_odbc_benchmarks.py" -v
```

The setup uses Git to fetch the Google Benchmark revision pinned in
`CMakeLists.txt`, or reuses the checkout from a standard CMake build directory.
For a checkout elsewhere, set `GBENCH_COMPARE` to the path of its
`tools/compare.py`. Once provisioned, the tests run offline: no C++ build, SQL
Server, or ODBC driver is required. A missing official tool is an error, not a skip.

## Dedicated perf lab

`perf-lab/run-benchmarks.sh` and `perf-lab/run-benchmarks.ps1` build the harness
once. Two independent comparisons gate: the candidate OFF vs the pinned Rust
baseline and MARS ON vs OFF on the **same candidate**. A third, informational
comparison uses the pinned Microsoft version only when already present. Neither
runner installs a vendor driver. An absent, differently versioned, disabled, or
failed reference leg is identified in `results/reference-status.txt`; incomplete
reference data does not enter the comparison.

Linux uses a run-private unixODBC catalog. Windows temporarily registers the
candidate and baseline DLLs under `MSSQL Rust ODBC Perf Candidate` and
`MSSQL Rust ODBC Perf Baseline`, then restores the prior registry values during
cleanup, including on failure. Registration requires permission to write the
machine ODBC registry. The runner verifies each alias resolves to the
corresponding repository-built DLL before setup and does not change the
Microsoft driver registration. It reads both from the 64-bit registry view,
where the x64 harness's Driver Manager resolves them. The ordinary
candidate/baseline legs still alternate order per scenario, with the optional
reference between them. Advance
the historical baseline via `perf-lab/baseline-commit.txt`. Both Rust drivers
build with the candidate's `rust-toolchain.toml` toolchain, recorded as
`driver_toolchain` in `results/odbc-context.txt`; a run whose active toolchain is
missing or different fails before building.

### Same-candidate MARS and the PR smoke invocation

`mssql_odbc_bench --odbc-list-workloads` lists the native catalog without a
connection: 29 ordinary workloads in 13 scenarios, plus `mars_overlap`. The
same executable, registered candidate, tables, queries, operation counts, and
bindings serve both ordinary legs. `ODBC_BENCH_MARS=off` or `on` sends
`MARS_Connection=No` or `Yes`. A connected `SQL_COPT_SS_MARS_ENABLED` readback
must match, including on every short-lived `connect` handle; its extra checks
are outside the timer. `connect` retains the historical driver's default packet
size, recorded and required to match between candidate modes. The older Rust
baseline uses `legacy-default`: **no** MARS keyword or unsupported getter.

The only ON-only scenario submits two ordered 32,768-row queries on two HSTMTs
of one HDBC. It fetches A's first row before submitting B, then interleaves
positive A and negative B values to exhaustion and verifies both end markers.
It is reported separately and never used as an OFF comparison.

For a **PR smoke**, use the configured TCP SQL environment above, the built
benchmark executable and the in-tree candidate known to the host Driver
Manager. No fixture-table setup, baseline, vendor reference or NumPy/SciPy
is needed for this invocation:

```text
python mssql-odbc-bench/perf-lab/run-mars-pairs.py --benchmark <bench-executable> --driver "<candidate>" --smoke --output-dir results
```

This runs one pair of both latency workloads (four calls per sample) and
the overlap. Wrong/missing modes, missing samples, unequal counters and
incomplete overlap fail the smoke. Its `results/mars-smoke/smoke.json`
records the checks, **not** a performance verdict; the lab comparator rejects
smoke artifacts.

**Scheduled runs** leave the scenario and operation overrides unset and collect
four adjacent pairs for **every** ordinary workload, ON first in every other
pair. A pair's ratio is its ON median over its OFF median. A workload **fails**
when the lower one-sided 90% bound on its geometric-mean pair ratio is above its
allowed margin, and **passes** when the upper bound is below it. Otherwise its
whole scenario runs 4 more pairs, up to 12, where the median pair ratio decides
([sequential decision](perf-lab/mars-gate-policy.md#sequential-decision)). A
run stopped earlier with `run-mars-pairs.py --max-pairs` reports such a
workload **inconclusive**, which fails.
The margin is 5%, unless
[`perf-lab/mars-gate-policy.md`](perf-lab/mars-gate-policy.md) allows that
workload more on that host for SQL Server's own, measured MARS cost
(`perf-lab/mars-gate-allowances.json`). The report shows each workload's
pairs, bounds, margin and SQL Server share: the extra SQL Server CPU with MARS
ON, as a share of the OFF time, from the counter the workload's allowance names
(marked `(process)` for `server_process_cpu_seconds`), otherwise from
`server_cpu_seconds`. No historical or
Microsoft sample votes. The combined `results/comparison.json` retains the
historical `benchmarks` and adds `mars.benchmarks` and `mars.overlap`. Native
JSON is retained separately in `results/mars/round<N>/<scenario>-{off,on}.json`,
rounds 1–4 and up to 12 for an extended scenario, and in
`results/mars/overlap-on.json`. `results/mars/run.json` records the stage plans,
which the comparator recomputes and checks. Each host has its own verdict.

### Historical baseline gate and confirmation

The default regression threshold is **5%** (`1.05`), matching the fixed-baseline
`mssql-tds` runner, and a confirmed regression **fails the run by default**.

The initial five-sample median is a screening pass, not the verdict. It selects
the candidate-vs-baseline regressions plus at most three of the largest apparent
improvements, and the runner then re-measures exactly those benchmarks with the
candidate and the pinned baseline back-to-back for **four confirmation rounds**.
The runners alternate which driver runs first to cancel stable position effects.
A result counts only when it reproduces in at least **3 of 4** rounds. The
headline wall-time change for a re-measured benchmark is the median of those
four confirmation ratios; the initial pass that triggered the re-measurement is
excluded so the outlier under test does not vote on its own verdict. Regression
hits are tracked independently from the initial direction, so an apparent
improvement that reverses into a 3-of-4 regression still fails the gate. Microsoft
ODBC stays informational and never gates.

The harness filters by scenario rather than by benchmark id, so the runner maps
each flagged benchmark back to its scenario and re-runs those scenarios only.
Confirmation raw JSON, ratios, and per-round comparisons are kept under
`results/confirm/round<N>/`; the pre-confirmation comparison is kept under
`results/initial/`. Only the final report is written as `summary.md`.

### Comparison engine

Historical pairwise comparison is done by Google Benchmark's own `tools/compare.py` and
`gbench.report`, taken from the pinned v1.9.1 checkout in the CMake build tree,
so the tool and the harness stay on the same version. It runs for the Rust
baseline vs candidate and, if available, Microsoft vs candidate; its text and JSON
outputs are retained. `.pipeline/scripts/compare-odbc-benchmarks.py` remains a
thin policy/report wrapper: exact benchmark-set validation, the combined
three-way report, custom throughput counters and pins, the gate, the
confirmation overrides, and the Azure DevOps Markdown.

The Mann-Whitney U test is disabled explicitly (`--no-utest`). Google Benchmark
documents nine repetitions as the minimum for a meaningful U test and the lab
runs five, so its p-values would be published without being trustworthy;
reproduction is established by the confirmation rounds instead. The official
Python code imports NumPy and SciPy at module scope even with `--no-utest`, so
both runners provision pinned NumPy 2.2.6 and SciPy 1.15.3 into a private
virtualenv under `target/` when the host interpreter lacks them, and record those
versions in `results/odbc-context.txt`.

### Noise controls

Both runners capture a SQL Server configuration snapshot with sqlcmd (the shared
`mssql-tds-bench/perf-lab/sql-config-dump.sql`) to `results/sql-config.txt`, and
bracket the initial pass and every confirmation round with CPU
frequency/utilization samples in `results/cpu-telemetry.csv`. Both record the
host's kernel in `results/odbc-context.txt`: `uname -a` on Linux, `ver`'s build
on Windows. Both honor `PERF_CLIENT_CPUS`/`BENCH_CPUS` for client CPU pinning.

Large-buffer allocation is tuned per platform because each retrieval allocates
bound rowset buffers for up to 600 columns by 1000 rows. Linux raises
`MALLOC_MMAP_THRESHOLD_` and disables heap trimming so those buffers are reused
instead of being re-mmapped and re-faulted every repetition. Windows has no
environment-level equivalent, so it keeps the child off the debug heap
(`_NO_DEBUG_HEAP`), raises the process priority class (inherited by every
benchmark leg), and requests the High performance power scheme; priority and
power scheme are restored when the run ends, as are process affinity and the
prior `_NO_DEBUG_HEAP` environment state.

Connection-churn network tuning is deliberately **not** applied. The
`mssql-tds` runner widens the ephemeral port range and enables TIME_WAIT reuse
for its `concurrent_connects` benchmark, which opens tens of thousands of
short-lived connections. This harness holds one `OdbcSession` connection for
the whole process; only `connect/sql_login_tls/connect_close` opens more, one
for validation, 10 for warm-up and 100 per sample, so 511 short-lived
connections per process at five repetitions. That is far below the ephemeral
port range, so there is still no port pressure to relieve.

### Report

The shared PerfTest template uploads `results/summary.md` to the Azure DevOps
Summary tab. It starts by distinguishing the regression-gating Rust-baseline
comparison from the non-gating Microsoft-driver reference gap, then shows the
gate verdict and a three-median wall-time table,
then shows separate candidate-vs-baseline and candidate-vs-Microsoft diverging
bar tables, then an initial-vs-confirmed section listing what was flagged, how
many rounds reproduced it, and the confirmed change. Green means lower wall time
and red means higher wall time. One square represents about five percentage
points, capped at 20 squares so the expected 60-95% ODBC differences stay
readable. Every row also states the exact wall-time change and
comparator/candidate speedup factor; `⟳` marks a re-measured benchmark. The
Microsoft section explains that “informational” means it cannot fail this run,
not that the gap is insignificant. The runner echoes the same report to the step
log.

### Perf-lab environment

| Variable | Default | Purpose |
|---|---|---|
| `ODBC_BENCH_REPETITIONS` | `5` | Samples per driver/workload |
| `ODBC_BENCH_REFERENCE` | `auto` | Use an already installed, exactly pinned Microsoft reference; `off` disables the optional leg |
| `ODBC_BENCH_CANDIDATE_DRIVER`, `ODBC_BENCH_BASELINE_DRIVER` | named aliases above | Override the two temporary Windows lab aliases; the DLL checks still apply |
| `ODBC_BENCH_REGRESSION_RATIO` | `1.05` | Historical candidate-vs-baseline threshold |
| `ODBC_BENCH_IMPROVEMENT_VERIFY_RATIO` | regression ratio | Threshold for verifying apparent wins |
| `ODBC_BENCH_IMPROVEMENT_VERIFY_MAX` | `3` | Cap on re-measured improvements |
| `ODBC_BENCH_CONFIRM_RUNS` | `4` | Historical confirmation rounds |
| `ODBC_BENCH_CONFIRM_QUORUM` | majority (`3`) | Historical rounds required to confirm |
| `ODBC_BENCH_FAIL_ON_REGRESSION` | `1` | Set `0` to publish the report without gating |
