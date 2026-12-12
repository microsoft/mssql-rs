# Using MARS: guidance for applications

Multiple Active Result Sets (MARS) lets one connection run several requests at
once. Each request gets its own logical session, and the sessions share the
connection's TCP or TLS stream through `[MC-SMP]`. Every library in this
repository leaves MARS off by default.

Turn MARS on when the application needs more than one active statement on a
connection. It is a capability, not a speed-up: most workloads take about as
long with MARS as without it, a few take longer, and a few are faster.

## When to turn MARS on

- **The application keeps a result set open while it runs other statements on
  the same connection**: queries nested inside a loop over an open cursor, an
  ORM loading related rows while a query still streams, updating rows while
  reading others. Without MARS the second statement fails; the ODBC driver
  reports `HY000` "Connection is busy with results for another command", as
  Microsoft ODBC Driver 18 does.
- **Several statements must be active at once inside one transaction.** A
  transaction belongs to its connection, so separate connections cannot share
  it.

Before turning it on, check that the application does not begin a transaction
with T-SQL in one batch and end it in another; see
[Using MARS well](#using-mars-well).

## When to leave it off

- **Write-heavy workloads.** SQL Server does more work for each statement that
  arrives on a MARS session. Parameter-array inserts take 2–7% longer (5–7%
  with Microsoft ODBC Driver 18).
- **Uploading large values.** SQL Server lets a MARS client have only four
  packets in flight, so a 1 MiB `varbinary` parameter streamed with
  `SQLPutData` takes 15% longer (9% with Microsoft ODBC Driver 18).
- **Parallel work.** SQL Server interleaves the requests of a MARS connection;
  it does not run them in parallel. Use several connections, for example from a
  pool.
- **Large results from Azure SQL Database or SQL Server 2016 and earlier.** See
  [Large reads depend on the server](#large-reads-depend-on-the-server).

## Measured cost

Change in time with MARS on against MARS off, for the same driver build.
Negative means faster with MARS.

| Workload | This driver, Windows | This driver, Linux | Microsoft ODBC Driver 18, Windows |
|---|---:|---:|---:|
| Fetch 64 to 1,000 rows per call (7 workloads, up to 2 million rows) | −1.1% to +2.7% | −0.1% to +1.8% | — |
| Fetch 1,000 rows of 600 columns per call | +1.1% | +3.0% | — |
| Fetch one row per call (100,000 and 200,000 rows) | +2.9%, −0.1% | +0.2%, +1.5% | — |
| Fetch one row per call and read its columns with `SQLGetData` (3 workloads) | +0.8% to +2.5% | +0.7% to +1.0% | — |
| Small queries: `SELECT 1`, 16 KB of text | +0.4%, +0.4% | −3.0%, −2.4% | +2.3%, +2.4% |
| One-row queries with 1 to 1,000 parameters | +0.7% to +2.9% | +0.0% to +2.5% | +0.7% to +5.3% |
| SQLAlchemy checkout, Django `get` | +4.2%, +1.1% | +3.0%, −1.7% | +4.1%, +4.2% |
| Parameter-array insert of 2,000 rows | +6.8% | +4.2% | +6.4% |
| `mssql-python` `executemany` of 1,000 rows, 33 KB and 128 KB | +4.4%, +2.4% | +4.0%, +1.9% | +6.7%, +5.4% |
| 1 MiB `varbinary` streamed with `SQLPutData` | +15.4% | +14.8% | +9.3% |
| 1 MiB `nvarchar` streamed with `SQLPutData` | −3.3% | −2.3% | +2.2% |
| LOB reads with `SQLGetData` in 8 KB chunks | −13.6% | +2.3% | — |

Measured with `mssql-odbc-bench` by the CI performance gate on this driver's
commit `adc536e5`: on Windows with SQL Server 2025, and on Linux (Ubuntu 22.04)
with SQL Server 2022, each on one VM (32 vCPUs) running SQL Server and the
benchmark, over TLS with 16 KB packets. Each figure is the geometric mean of
four alternating pairs of five samples, or of 8 or 12 pairs when four did not
decide. Microsoft ODBC Driver 18 (18.6.2.1) was
measured the same way on Windows at an earlier commit of this driver. Over a
network every request also pays the round trip, with MARS or without it, so
small requests lose less, relatively, than here; uploads and, on older servers,
large reads lose more.

## Why

### SQL Server's cost per request

Every request and response passes through SQL Server's MARS session layer. For
the 2,000-row parameter-array insert, SQL Server's CPU per statement rose
12–13% with MARS with this driver and 14% with Microsoft ODBC Driver 18, so
neither driver can avoid it. The
[MARS gate policy](../mssql-odbc-bench/perf-lab/mars-gate-policy.md#sql-server-statement-cpu)
records the measurements.

### Uploads: four packets in flight

SQL Server grants a MARS client four packets of send credit and acknowledges
every second packet. A large upload therefore alternates between sending and
waiting, and no client setting changes that
([`MC-SMP 3.1.3.1`](protocols/spec-ambiguities.md#mc-smp-3131--31523--receive-window-wider-than-the-initial-four-packets)).
Through `mssql-tds`, a 1 MiB batch takes 2.5 times as long as without MARS
(2.8 times with TLS); through ODBC, where storing the value dominates, a 1 MiB
`varbinary` parameter takes 15% longer.

### Large reads depend on the server

For downloads the client grants the credit. With SQL Server 2017 or later this
driver starts each session at about 512 KiB of credit and grows it to about
8 MiB for a reader that keeps up (less with packets smaller than the default
8,000 bytes), so a 4 MiB result reads at 354 MiB/s with TLS against
403 MiB/s without MARS (SQL Server 2025). With servers older than SQL Server
2017, and with Azure SQL Database, which reports version 12.0, the driver keeps
the protocol's default of four packets per session, because those servers are
not verified to honor a wider window. With that window, a 4 MiB result read at
57 MiB/s, against 747 MiB/s without MARS on the same path, and the gap widens
as round trips get longer.

### Where MARS is faster

With MARS on, the driver's I/O task works alongside the application thread. It
encrypts and sends one packet of a streamed `nvarchar` value while the
application converts the next, and on Windows part of the network work of
chunked LOB reads overlaps the application's own. On Linux those reads take
about 2% longer with MARS.

## Using MARS well

- **Manage transactions through the API.** SQL Server rolls back a transaction
  that a MARS batch begins with T-SQL `BEGIN TRAN` and leaves open when the
  batch ends (error 3997), so a `BEGIN TRAN` sent in one batch and a `COMMIT`
  sent in another stop working when MARS is turned on. Begin and end
  transactions through the library instead, as Microsoft's MARS guidance also
  recommends; in ODBC, turn `SQL_ATTR_AUTOCOMMIT` off and call `SQLEndTran`.
  One transaction spans every session of the connection, and SQL Server refuses
  to commit or roll back while another request in it is active (error 3981).
  `SQLEndTran` closes the connection's open cursors first; with the other
  libraries, finish or close other requests before ending a transaction.
- **Read results to the end, or close them.** A request keeps its session busy
  until its results are read. A statement closed with rows still unread is
  cancelled, usually at the cost of a round trip, before its session is reused.
  If the driver cannot confirm that a request has stopped, it closes the
  connection rather than reuse a session whose request may still run.
- **Do not change the database or language in overlapping batches.** SQL
  Server gives each MARS batch a copy of the connection's settings and copies it
  back when the batch ends, so a `USE` in one batch can be undone by another
  that ends later. The driver reads the settings again before the next request
  that runs alone. ODBC's `SQL_ATTR_CURRENT_CATALOG` then reports the database
  the server uses, which can differ from what Microsoft ODBC Driver 18 reports
  ([parity deviation 49](../mssql-odbc/docs/parity-deviations.md)).
- **Expect long statements to hold up the others.** SQL Server switches between
  the requests of a connection only while a statement returns rows (for example
  `SELECT`, `FETCH`, `RECEIVE`). Other statements, such as a long `UPDATE`, run
  to completion first.
- **Each active statement uses a session of its own.** The connection keeps up
  to 10 idle sessions for reuse and closes the rest.
- **Pools keep MARS and non-MARS connections apart.** `mssql-rs` pools each
  `Config` separately, and `mssql-py-core` includes `mars_enabled` in its pool
  key.
- **ODBC reports one active statement.** `SQL_ACTIVE_STATEMENTS` is 1 with MARS
  on or off, as Microsoft ODBC Driver 18 reports.

## Turning it on

| Library | Setting |
|---|---|
| `mssql-tds` | `ClientContext::mars_enabled = true`; run concurrent requests with `TdsClient::create_request()` |
| `mssql-rs` | `Config::mars(true)` |
| `mssql-odbc` | `MARS_Connection=Yes` in the connection string, or `SQL_COPT_SS_MARS_ENABLED` (1224) set to `SQL_MARS_ENABLED_YES` before connecting |
| `mssql-py-core` | `mars_enabled=True` |
| `mssql-js` | `marsEnabled: true`; run concurrent requests with `SqlJsConnection.createRequest()` |

## More

- [MARS design](mars-design.md): sessions, flow control, transactions and
  recovery.
- [MARS gate policy](../mssql-odbc-bench/perf-lab/mars-gate-policy.md): how CI
  measures MARS on against off, and the workloads allowed SQL Server's cost.
- [Microsoft's MARS guidance](https://learn.microsoft.com/en-us/sql/connect/oledb/features/using-multiple-active-result-sets-mars):
  interleaving rules and recommendations that apply to every driver.
