# Using MARS: guidance for applications

Multiple Active Result Sets (MARS) lets one connection run several requests at
once. Each request gets its own logical session, and the sessions share the
connection's TCP or TLS stream through `[MC-SMP]`. Every library in this
repository leaves MARS off by default.

Turn MARS on when the application needs more than one active statement on a
connection. It is a capability, not a speed-up: most workloads take about as
long with MARS as without it, a few take longer, and two are faster.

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

## When to leave it off

- **Write-heavy workloads.** SQL Server does more work for each statement that
  arrives on a MARS session. Parameter-array and prepared inserts take 4–6%
  longer, and 5–7% longer with Microsoft ODBC Driver 18.
- **Uploading large values.** SQL Server lets a MARS client have only four
  packets in flight, so a 1 MiB `varbinary` parameter streamed with
  `SQLPutData` takes 12% longer (9% with Microsoft ODBC Driver 18).
- **Parallel work.** SQL Server interleaves the requests of a MARS connection;
  it does not run them in parallel. Use several connections, for example from a
  pool.
- **Large results from Azure SQL Database or SQL Server 2016 and earlier.** See
  [Large reads depend on the server](#large-reads-depend-on-the-server).

## Measured cost

Change in time with MARS on against MARS off, for the same driver build.
Negative means faster with MARS.

| Workload | This driver | Microsoft ODBC Driver 18 |
|---|---:|---:|
| Fetch 64 or 1,000 rows per call (7 workloads, up to 2 million rows or 600 columns) | −1.2% to +1.4% | — |
| Fetch one row per call (100,000 and 200,000 rows) | +3.7%, +1.5% | — |
| Small queries: `SELECT 1`, 16 KB of text | +0.6%, +4.0% | +2.3%, +2.4% |
| One-row queries with 1 to 1,000 parameters | 0% to +5% | +0.7% to +5.3% |
| SQLAlchemy checkout, Django `get` | +4.3%, +0.6% | +4.1%, +4.2% |
| `executemany` insert of 2,000 rows | +6.0% | +6.4% |
| Prepared inserts of 1,000 rows, 33 KB and 128 KB | +4.8%, +3.7% | +6.7%, +5.4% |
| 1 MiB `varbinary` streamed with `SQLPutData` | +11.6% | +9.3% |
| 1 MiB `nvarchar` streamed with `SQLPutData` | −5.7% | +2.2% |
| LOB reads with `SQLGetData` in 8 KB chunks | −9.8% | — |

Measured with `mssql-odbc-bench` on one Windows VM (32 vCPUs) running SQL
Server 2025 and the benchmark, over TLS with 16 KB packets: four alternating
pairs of five samples per workload, as the CI performance gate runs them. This
driver is at commit `2db6557d`; Microsoft ODBC Driver 18 is 18.6.2.1. Over a
network every request also pays the round trip, with MARS or without it, so
small requests lose less, relatively, than here; uploads and, on older servers,
large reads lose more.

## Why

### SQL Server's cost per request

Every request and response passes through SQL Server's MARS session layer. For
inserts, SQL Server's CPU per statement rose 12–14% with MARS, with this driver
and with Microsoft ODBC Driver 18 alike, so neither driver can avoid it. The
[MARS gate policy](../mssql-odbc-bench/perf-lab/mars-gate-policy.md#sql-server-statement-cpu)
records the measurements.

### Uploads: four packets in flight

SQL Server grants a MARS client four packets of send credit and acknowledges
every second packet. A large upload therefore alternates between sending and
waiting, and no client setting changes that
([`MC-SMP 3.1.3.1`](protocols/spec-ambiguities.md#mc-smp-3131--31523--receive-window-wider-than-the-initial-four-packets)).
Through `mssql-tds`, a 1 MiB batch takes 2.5 times as long as without MARS
(2.8 times with TLS); through ODBC, where storing the value dominates, a 1 MiB
`varbinary` parameter takes 12% longer.

### Large reads depend on the server

For downloads the client grants the credit. With SQL Server 2017 or later this
driver starts each session at 512 KiB of credit and grows it to 8 MiB for a
reader that keeps up, so a 4 MiB result reads at 354 MiB/s with TLS against
403 MiB/s without MARS (SQL Server 2025). Servers older than SQL Server 2017,
and Azure SQL Database, which reports version 12.0, keep the protocol's default
of four packets per session. With that window, a 4 MiB result read at
57 MiB/s, against 747 MiB/s without MARS on the same path, and the gap widens
as round trips get longer.

### Where MARS is faster

With MARS on, the driver's I/O task works alongside the application thread. It
encrypts and sends one packet of a streamed `nvarchar` value while the
application converts the next, and part of the network work of chunked LOB
reads overlaps the application's own.

## Using MARS well

- **Read results to the end, or close them.** A request keeps its session busy
  until its results are read. A statement closed with rows still unread is
  cancelled, usually at the cost of a round trip, before its session is reused.
  If the driver cannot confirm that a request has stopped, it closes the
  connection rather than reuse a session whose request may still run.
- **End transactions through the API.** One transaction spans every session of
  the connection, and SQL Server refuses to commit or roll back while another
  request in it is active (error 3981). `SQLEndTran` closes the connection's
  open cursors first; with the other libraries, finish or close other requests
  before ending a transaction. Prefer API calls to T-SQL `BEGIN`, `COMMIT` and
  `ROLLBACK`, as Microsoft's MARS guidance also does.
- **Do not change the database or language in overlapping batches.** SQL
  Server gives each MARS batch a copy of the connection's settings and copies it
  back when the batch ends, so a `USE` in one batch can be undone by another
  that ends later. The driver reads the settings again before the next request
  that runs alone. ODBC's `SQL_ATTR_CURRENT_CATALOG` then reports the database
  the server uses, which can differ from what Microsoft ODBC Driver 18 reports
  ([parity deviation 48](../mssql-odbc/docs/parity-deviations.md)).
- **Expect long statements to hold up the others.** SQL Server switches between
  the requests of a connection only while a statement returns rows (`SELECT`,
  `FETCH`, `RECEIVE`). Other statements, such as a long `UPDATE`, run to
  completion first.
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
