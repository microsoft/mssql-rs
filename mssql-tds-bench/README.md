# mssql-tds-bench

A **fixed Criterion harness** for benchmarking [`mssql-tds`](../mssql-tds) with a
**swappable dependency**, so a stable baseline build and a candidate build can be
compared on the same host with only the `mssql-tds` source swapped.

See [`../docs/perf-testing-plan.md`](../docs/perf-testing-plan.md)
for the full design and rationale.

## How isolation works

The harness code, Criterion version, and toolchain stay byte-for-byte identical
across runs. The `mssql-tds` dependency in [`Cargo.toml`](Cargo.toml) always points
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

Each benchmark creates its own session temp tables / temp procedures, so **no
server-side setup script is required** — the objects vanish when the connection
closes.

## Running locally

Run from the repository root with the connection environment below configured.
The full suite requires SQL Server 2022 or later and database compatibility
level 160 or later for `GENERATE_SERIES`.

```sh
# Require a server rather than silently skipping benchmarks (POSIX shell)
export BENCH_REQUIRE_SERVER=1

# Run everything
cargo bench -p mssql-tds-bench

# A single bench file
cargo bench -p mssql-tds-bench --bench query_rows

# Save a named baseline, then compare
cargo bench -p mssql-tds-bench -- --save-baseline base
# (swap the ../mssql-tds source to the candidate, re-run — see perf-lab/run-benchmarks.sh)
cargo bench -p mssql-tds-bench -- --save-baseline candidate
critcmp base candidate
```

`BENCH_REQUIRE_SERVER=1` makes missing connection settings or an unreachable
server fatal; use it for validation and baseline comparisons, as the perf-lab
runners do. In PowerShell, set `$env:BENCH_REQUIRE_SERVER = '1'`. Without it,
benchmarks skip gracefully, allowing CI to run the bench binaries without a DB.

## Environment contract

Connection settings shared with `mssql-tds/benches/perf.rs`:

| Variable | Purpose |
|----------|---------|
| `DB_HOST`, `DB_PORT` | connection target |
| `DB_USERNAME`, `SQL_PASSWORD` | credentials (`SQL_PASSWORD` falls back to `/tmp/password`) |
| `TRUST_SERVER_CERTIFICATE`, `CERT_HOST_NAME` | TLS validation |
| `BENCH_ENCRYPT` (`strict`\|`on`\|`off`, default `on`) | encryption setting |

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

1. Build and run the candidate (`mssql-tds` = working tree) with `--save-baseline candidate`.
2. Replace the `mssql-tds` source at `../mssql-tds` in place with a local
   `git worktree` checkout of the commit in `perf-lab/baseline-commit.txt`, and run
   `--save-baseline base`.
3. `critcmp base candidate` into `results/comparison.txt`.

Windows images must provide Git or an installed `winget`/Chocolatey package
manager. The runner can install Git through either manager, but does not bootstrap
Chocolatey by evaluating downloaded scripts or bypassing execution policy.

The harness is always built from the candidate tree (it does not exist at the
baseline commit); only the `mssql-tds` *source* is swapped, so the harness, Criterion
version, and toolchain stay constant. Cargo resolves every workspace member, and every
member's path dev-dependencies, even for `cargo bench -p`. So, for both builds, the
runners temporarily narrow the workspace to the harness and `mssql-tds`, and drop
`mssql-tds`'s dev-dependencies, which are used only by its own tests and never reach
the bench binaries. Otherwise a current sibling crate such as `mssql-odbc` or
`mssql-mock-tds` can request an `mssql-tds` feature the pinned baseline lacks, and the
baseline fails to resolve. The runners fail if Cargo reports any other workspace member,
and restore both manifests byte-for-byte after building or on failure. Workspace
profiles and lints are preserved.

The runner regression checks need Cargo and Git, but no SQL Server:
`python -m pytest scripts/test_perf_lab_runner.py -q` (Bash and PowerShell paths
run when their shells are available).

`SQL_SERVER` and `SQL_PASSWORD` are injected
by the lab template. The baseline commit is advanced via a pull request that edits
`perf-lab/baseline-commit.txt`; see [`perf-lab/MONITORING.md`](perf-lab/MONITORING.md)
for how the weekly runs are triaged and when the baseline may be advanced.
