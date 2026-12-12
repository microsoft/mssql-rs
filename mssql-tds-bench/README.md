# mssql-tds-bench

A **fixed Criterion harness** for benchmarking [`mssql-tds`](../mssql-tds) with a
**swappable dependency**, so a stable baseline build and a candidate build can be
compared on the same host with only the `mssql-tds` source swapped.

See [`../docs/perf-testing-plan.md`](../docs/perf-testing-plan.md)
for the full design and rationale.

## How isolation works

The workload source, Criterion version, and toolchain are held constant.
The `mssql-tds` dependency in [`Cargo.toml`](Cargo.toml) always points
at `../mssql-tds`; isolation comes from swapping the **source** at that path between
runs rather than building a different harness:

- **candidate** — `../mssql-tds` is the current working tree.
- **baseline** — `../mssql-tds` is replaced in place with a checkout of the commit
  pinned in [`perf-lab/baseline-commit.txt`](perf-lab/baseline-commit.txt) (see
  [`perf-lab/run-benchmarks.sh`](perf-lab/run-benchmarks.sh)).

This controls the build inputs, not server or host conditions. A significant
delta still needs confirmation across runs; see the
[monitoring runbook](perf-lab/MONITORING.md#what-the-quorum-does-not-cover).
The baseline is pinned by a **commit SHA committed to
`perf-lab/baseline-commit.txt`**; advancing it requires a pull request that edits
that file, so every move is reviewed and recorded in git history.

## Benchmarks

| Bench file | Scenarios |
|------------|-----------|
| `connection` | single connect/close; N concurrent connects (50/100) |
| `query_rows` | simple SELECT; N-row reads (100/1k/10k); single INSERT |
| `query_procs` | `sp_executesql`; stored procedure; stored procedure with OUTPUT parameter |
| `query_prepared` | prepared execute (`sp_prepare`/`sp_execute`); one-shot `sp_prepexec`; batched statements; repeat prepared execute with 1000 INT/NVARCHAR/FLOAT parameters |
| `datatypes` | primitives; VARCHAR/NVARCHAR; temporal types; LOB (1 MB/20 MB, byte throughput) |
| `bulk` | `BulkCopy` insert across batch sizes 500/5,000 |
| `tds_specific` | packet-size sensitivity (4096/8192/32768); zero-copy `next_row` row-iteration throughput |
| `tds_perf` | the existing `mssql-tds --bench perf` sources and IDs: login, mixed row iteration, multi-result fetch and encrypted large fetch |
| `mars_overlap` | two active requests on one physical connection, interleaved over 128 × 2 KiB tagged rows on each request, with cold and cached logical sessions; `parallel_4x`, four requests reading 5,000 × 200-byte rows each from their own tasks |
| `mars_workloads` | one request at a time, on the client with MARS off and through a MARS request with it on: `tiny_cmd` (`SELECT 1`), `big_result` (20,000 × 200-byte rows, about 4 MiB) and `big_send` (a 1 MiB batch) |

Both MARS benchmarks, and `query_prepared` when `native-perf` builds it, also
count the heap allocations, and the bytes they request, of each workload
iteration across every thread, the driver's tasks included: their binaries
install `mssql_tds_bench::alloc::CountingAlloc` as the global allocator, and
after Criterion measures a workload, a separate pass counts a fixed number of
iterations outside its timing. The allocator counts only during that pass, and
the historical gate's builds of `query_prepared` (without the `mars-workloads`
feature) do not install it.

Each benchmark creates its own session temp tables / temp procedures, so **no
server-side setup script is required** — the objects vanish when the connection
closes.

## Running locally

Run from the repository root with the connection environment below configured.
The full suite requires SQL Server 2022 or later and database compatibility
level 160 or later for `GENERATE_SERIES`.

```sh
# Candidate OFF and ON, plus cold and warm genuine overlap. Use a fresh output directory.
cargo run -p mssql-tds-bench --bin native-perf -- pairs smoke target/native-tds-pr
cargo run -p mssql-tds-bench --bin native-perf -- pairs full target/native-tds-lab

# Functional validation without SQL Server, vendor driver or credentials:
cargo run -p mssql-tds-bench --features mock-smoke --bin native-perf -- pairs mock-smoke target/mars-native-tds-smoke
cargo nextest run -p mssql-tds-bench --bin native-perf

# An individual normal workload (POSIX shell; in PowerShell set $env:BENCH_MARS).
BENCH_MARS=on cargo bench -p mssql-tds-bench --bench query_rows -- '^simple_select_one_row$'
BENCH_MARS=on cargo bench -p mssql-tds-bench --features mars-workloads --bench mars_overlap
BENCH_MARS=off cargo bench -p mssql-tds-bench --features mars-workloads --bench mars_workloads
```

On Windows, omit `--release` from `cargo run` so the nested build does not try
to replace the running `native-perf.exe`. The measured workloads still use
Cargo's optimized `bench` profile.

`smoke` selects `connect_only`, `row_iteration/iter_rows`, `simple_select_one_row`,
`mars_workloads/tiny_cmd` and the three overlap cases, with short, non-gating
samples. `full` runs every paired workload (one active request at a time), the
`mars_workloads` included, in both modes and measures overlap separately. For
`mars_overlap/cold`, login is outside the timer on each iteration;
`mars_overlap/warm` and `mars_overlap/parallel_4x` prime reusable logical
sessions before timing.
`mock-smoke` runs `connect_only`, `connect_close` and **all three overlap
benchmarks** against the in-tree TCP responder. The mock emits a single TDS
packet per result; its smaller fixture uses 16 × 200-byte PLP payloads per
request, split into 192-byte SMP frames. The SQL workload remains 128 × 2 KiB
per request across multiple TDS packets. Normal SQL measurements never substitute
the mock when SQL Server is unavailable.

Workload IDs and timing boundaries are unchanged across each OFF/ON pair. Within
a binary the same candidate executable is used; screen order alternates by
binary, then reverses on successive confirmation pairs. `mars-results.json`
records OS, revision, driver/server versions, fixture, elapsed means (ns per
iteration), throughput units/quantity, `on_over_off` and the verdict, and for
the benchmarks that count them the allocations and bytes allocated per iteration
in each mode. The raw
Criterion variants are named `mars_off` and `mars_on`, under `mars-criterion`.
Overlap has no OFF counterpart. Missing samples or allocation counts,
mismatched IDs or throughput units, a refused negotiation, and missing TCP SQL
settings fail the run.
Only implicit test discovery can skip an unconfigured database.

In `full`, the `mars_workloads`, `prepared_params`, `packet_size_sensitivity`,
`fetch_large_encrypted` and `*/decode` workloads also record SQL Server's CPU:
after Criterion measures one, a separate pass runs it for at least 2 seconds
while a MARS-off monitor connection reads the counters the ODBC harness reads
(`sys.dm_os_schedulers` and `sys.dm_os_sys_info`, which need
`VIEW SERVER STATE`). Each pair then
reports SQL Server's extra CPU per iteration with MARS on, as a percent of the
MARS off time (`sql_server_share_percent`), and each workload the median of
its pairs, for each counter: its schedulers' workers, and its whole process,
which also counts the socket I/O where MARS costs SQL Server most. A SQL Server
CPU allowance names the counter its cost shows in. A counter SQL Server does
not report leaves its share unmeasured:
Express and LocalDB report only the process's CPU. The same passes record the
client's own CPU (`client_cpu_percent`: its extra CPU per iteration with MARS
on, as a percent of the MARS off time, and on Windows its extra cycles, which
do not wait for a 15.6 ms clock tick). The gate reports it and does not decide
on it.

An allowance raises one workload's limit on one host by a cost measured, or
predicted, on SQL Server's side: [perf-lab/mars-gate-policy.md](perf-lab/mars-gate-policy.md)
explains them and `perf-lab/mars-gate-allowances.json` lists them;
`perf-lab/mars-gate-derivations.json` keeps the lab pairs each was derived from,
which a unit test replays through it. `native-perf`
checks that file in every scope and applies it only in `full`.

## Environment contract

Connection settings shared with `mssql-tds/benches/perf.rs`:

| Variable | Purpose |
|----------|---------|
| `DB_HOST`, `DB_PORT` | connection target |
| `DB_USERNAME`, `SQL_PASSWORD` | credentials (`SQL_PASSWORD` falls back to `/tmp/password`) |
| `TRUST_SERVER_CERTIFICATE`, `CERT_HOST_NAME` | TLS validation |
| `BENCH_ENCRYPT` (`strict`\|`on`\|`off`, default `on`) | encryption setting |
| `BENCH_MARS` (`off`\|`on`, default `off`) | request and assert the negotiated transport on every candidate connection, including packet-size and fresh connection cases |

Criterion tuning knobs (defaults chosen for noisy, network-bound runs):

| Variable | Default | Purpose |
|----------|---------|---------|
| `BENCH_WARMUP_SECS` | `5` | warm-up time per benchmark (seconds); longer than Criterion's 3s default so the SQL plan cache, buffer pool, and tempdb settle before measurement |
| `BENCH_SECS` | `20` | measurement time per benchmark (seconds) |
| `BENCH_SAMPLES` | `20` | sample size (more samples → tighter confidence interval) |
| `BENCH_SIGNIFICANCE` | `0.05` | significance level |
| `BENCH_NOISE` | `0.05` | noise threshold |
| `BENCH_BULK_ROWS` | `10000` | rows for the bulk-insert bench |
| `BENCH_ITER_ROWS` | `50000` | rows for the row-iteration bench |

CPU pinning (used by `perf-lab/run-benchmarks.sh` when SQL Server is colocated):

| Variable | Purpose |
|----------|---------|
| `PERF_CLIENT_CPUS` | core set the perf lab reserves for the benchmark client, disjoint from SQL Server's cores (e.g. `16-31`); the testScript pins `cargo bench` to it with `taskset` |
| `BENCH_CPUS` | local override for `PERF_CLIENT_CPUS` |

## Fixed-baseline comparison on the perf lab

`perf-lab/run-benchmarks.sh` (Linux) and `perf-lab/run-benchmarks.ps1` (Windows)
are the testScripts run by the shared `PerfTest` lab template, one ADO definition
per platform (`.pipeline/perf-baseline-linux-pipeline.yml` and
`.pipeline/perf-baseline-windows-pipeline.yml`). They run on a dedicated perf-lab
VM and:

1. Build both sets of fixed-harness binaries. The pinned OFF build uses
   `--no-default-features`: it explicitly disables MARS without importing the
   later driver's negotiation or request APIs.
2. Measure the historical OFF binaries back-to-back, comparing `base` against
   `candidate` with `critcmp` (`results/comparison.txt` and `summary.md`).
3. Independently run `pairs full` against the candidate. A slowdown strictly
   greater than 5% is confirmed only when it recurs in at least 3 of 4 new
   confirmation pairs by default; the screen does not vote.

Windows images must provide Git or an installed `winget`/Chocolatey package
manager. The runner can install Git through either manager, but does not bootstrap
Chocolatey by evaluating downloaded scripts or bypassing execution policy.

The harness is always built from the candidate tree (it does not exist at the
baseline commit). `SQL_SERVER` and `SQL_PASSWORD` are injected
by the lab template. The baseline commit is advanced via a pull request that edits
`perf-lab/baseline-commit.txt`; see [`perf-lab/MONITORING.md`](perf-lab/MONITORING.md)
for how the weekly runs are triaged and when the baseline may be advanced.
