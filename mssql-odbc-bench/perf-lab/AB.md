# ODBC perf lab: A/B mode (research only, DO NOT MERGE)

This mode lives only on draft PR
[#1072](https://github.com/microsoft/mssql-rs/pull/1072)
(`dev/theekshna/odbc-perf-ab`). On `main`, definitions 2325 (Linux) and 2326
(Windows) stay a fixed-baseline gate for regressions of 5% or more. A measure
branch that carries this commit turns the same definitions into a paired
measurement of your mssql-odbc build against Microsoft ODBC (msodbcsql) and
against mssql-odbc at the `main` commit your branch started from. It reports
the gap to msodbcsql before and after your change, and the change itself, each
with a confidence interval and an A/A noise floor.

Rebased onto `main` at `783d1c41` (2026-12-19), which includes the bound MAX
`lobfetch` scenario (#1073); the rebase was conflict-free and the harness builds
cleanly. The `latency`, `params` and `orm` lab numbers were measured on
`1b084a8d`; `lobfetch` was measured on a branch carrying #1073 (see "Noise
floor"). When `main` moves far
enough to cause conflicts, rebase this branch onto `origin/main` and update this
line.

## Use

1. **Make a measure branch**: your perf branch plus this commit. Never push the
   commit onto the perf PR branch itself.

   ```bash
   git fetch origin main dev/theekshna/odbc-perf-ab
   git switch -c dev/<you>/perf-measure-<topic> <perf-branch>
   git cherry-pick origin/main..origin/dev/theekshna/odbc-perf-ab
   git push -u origin HEAD
   ```

2. **Check lab capacity.** Run at most 2 runs at once across the five perf
   definitions, which share the lab agents: ODBC 2325 and 2326, and TDS 2294,
   2298 and 2245. Queue only if both of these list nothing:

   ```bash
   for status in inProgress notStarted; do
     az pipelines runs list --org https://dev.azure.com/sqlclientdrivers --project mssql-rs \
       --pipeline-ids 2325 2326 2294 2298 2245 --status "$status" \
       --query "[].{run:id,def:definition.id,status:status,branch:sourceBranch}" -o table
   done
   ```

   Filter by `--status` instead of `--top` with a status `--query`: the list is
   not ordered by queue time, so `--top` can cut off a run that is still in
   progress.

   The agent pool, PerfLabWestUS2, has 2 agents and is shared with other
   teams' jobs, such as `sqlclient-perf-pr` and `mssql-jdbc-perf-windows`. An
   empty mssql-rs queue therefore does not guarantee a free agent; a queued run
   may wait.

   Avoid the scheduled `main` runs.
   - **2326:** Mon/Wed/Fri at 05:00 UTC, about 1 h.
   - **2325:** observed Sundays at 12:00 UTC, about 45 min. Its definition also
     lists Mon/Wed/Fri 06:00 UTC, but that schedule only runs when `main` has
     changed.

   A run takes setup (about 15 min on Linux, about 30 min on Windows) plus
   `budgetMinutes` plus one round.

3. **Queue** one or both definitions on the measure branch. Name the
   benchmarks your change targets as `primary`, before you see any result.

   ```bash
   az pipelines run --org https://dev.azure.com/sqlclientdrivers --project mssql-rs \
     --id 2326 --branch dev/<you>/perf-measure-<topic> \
     --parameters scenarios=params+orm primary=bind_1_int+django_get
   ```

4. **Read** `summary.md` on the run's Extensions tab or in the `perf-results`
   artifact. Top to bottom:
   - **Verdict:** one line for your `primary` benchmarks.
   - **Gap to msodbcsql:** bar charts for wall time and CPU, with main's and
     your branch's gap side by side.
   - **Your change vs main:** a bar per benchmark and metric, with its noise
     and verdict.
   - **Details:** the intervals, p-values and screening tables.
   - **Run settings.**

   `ab-results.json` holds every per-round difference, and `ab-legs.tsv`
   records the order, start time and duration of every leg.

| Parameter | Default | Meaning |
|---|---|---|
| `scenarios` | `latency+params+orm` | `+`-separated harness scenarios. `all` must be explicit; see sizing |
| `filter` | `none` | Runs only benchmarks whose name contains one of these `+`-separated substrings, for example `bind_1_int+django_get`; `none` runs every benchmark in `scenarios`. A scenario with no matching benchmark is skipped (listed as `scenarios_without_matches`); the run fails only if nothing matches. Use it to spend the budget on the benchmarks you care about |
| `primary` | `none` | `+`-separated substrings naming the benchmarks under test; see "Reading the result" |
| `baseline` | `merge-base` | `merge-base` = `git merge-base HEAD origin/main`; `pinned` = `baseline-commit.txt`; or a full SHA |
| `maxRounds` | 30 | Upper bound on rounds |
| `repetitions` | 3 | Harness repetitions per leg; the leg's value is their median |
| `budgetMinutes` | 60 | A round starts only if one more of the last round's length still fits |
| `aaControl` | true | Add the baseline-vs-baseline arm |
| `msodbcsql` | true | Add the Microsoft ODBC arm, for the gap table |
| `timeoutMinutes` | 120 | Perf VM step timeout. Keep it above setup + budget + one round |

Values may contain only `A-Za-z0-9_+./:-`, because `run-remote.sh` splices them
through `sed` and a remote shell. Filter terms match only the base benchmark name,
never the `/iterations:1/manual_time` suffix, and empty terms are ignored; this
keeps a benchmark whose setup was skipped from ever running.

### Sizing

A round runs 2 legs per arm per scenario: 8 legs with the default four arms
(A, B, A2, M), 6 without msodbcsql, 4 with neither. Expected time of one
mssql-odbc leg at 3 repetitions:

| Scenario | Linux | Windows |
|---|---|---|
| `latency` | 6 s | 6 s |
| `orm` | 5 s | 5 s |
| `params` | ~13 s | ~13 s |
| `getdata` | ~11 s | ~11 s |
| `lobwrite` | ~7 s | ~7 s |
| `narrow`, `wide`, `rowset` | ~5 s each | ~5 s each |
| `cursorfetch`, `varwidth` | ~2.5 s each | ~2.5 s each |
| `write`, `pywrite` | <2 s each | <2 s each |
| `connect` | ~2 s | ~53 s |

- The `latency` and `orm` rows were measured in A/B runs 200647 and 200678.
- `params` is scaled from runs 200734 and 200762, which measured 4 of its 5
  benchmarks at 10.6 s and 11.0 s per leg.
- The other rows are estimates: (repetitions + 0.3) × the sum of the scenario's
  sample times in regression runs 200716 and 200151.
- msodbcsql legs take their own time, which has not been measured in A/B mode
  yet. Expect it to be close to the mssql-odbc legs.
- The default set takes about 24 s per leg, so about 190 s per round with
  four arms; 60 minutes fits about 18 rounds.
- `scenarios=all` takes about 9 minutes per round on Linux and 12 on Windows,
  mostly `connect` there, so only 5–7 rounds fit the default budget.
- Prefer a focused `scenarios` set plus a `filter`. The MDE falls with √rounds,
  and `msodbcsql=false` buys about a third more rounds when you only need the
  change.

## Reading the result

- **The gap table comes first.** For every benchmark and metric it shows
  baseline vs msodbcsql and candidate vs msodbcsql, each with a 95% interval;
  positive means mssql-odbc is slower. The last column is the change (candidate
  vs baseline), which is what the verdicts below are about.
  - Both gaps come from the same rounds as the change, so they are paired, and
    drift cancels the same way.
  - A small change can shift the candidate's gap by less than either gap's
    interval. Judge the change from its own row, not by comparing the two gap
    cells.
- **Primary rows are the verdict.** The family is every primary benchmark ×
  metric (wall and CPU). Holm–Bonferroni across it keeps the chance of any false
  "improved"/"regressed" at 5%.
  - The interval shown is unadjusted 95%. The verdict uses the adjusted p.
  - A primary without enough rounds stays in the family with p = 1.
  - A primary term that matches nothing is flagged at the top.
- **Everything else is screening.** Each row is tested at 95% with no
  adjustment, so about 0.05 × N of N screening tests come out significant by
  chance; the summary prints that count. A screening hit is a hypothesis for
  the next run's `primary`, not a result.
- **Verdict logic v2.4** (recorded as `verdict logic v2.4` in every report).
  It differs from v2 only in how the comparisons are made, not in the rules:
  - v2.1 computes the A/A control over exactly the rounds the change used,
    which matters when a candidate leg lacks a value.
  - v2.2 compares the change with the A/A control in log space, so swapping
    which baseline copy is labelled A cannot flip a verdict (+2% and −1.96% are
    the same log ratio).
  - v2.3 fixes the arms, so a round that lacks one arm's legs (for example A2
    or msodbcsql) is skipped and counted, instead of comparing that round
    against a smaller baseline. v2.4 takes the arms from the whole run, as the
    runners choose them, and counts a round where a benchmark or metric vanished
    from every leg as skipped.

  Re-scoring every A/B run so far gives the same verdicts under v2, v2.1, v2.2,
  v2.3 and v2.4. A
  significant change is downgraded in two cases:
  - `unreliable (…, A/A larger than change)`: the two baseline copies differed
    by at least as much as the change.
  - `below A/A noise (…)`: the change is smaller than the A/A half-width.

  Otherwise it reads **improved** or **regressed**. A row whose A/A interval
  merely excludes 0 keeps its verdict with a ⚠️. A footnote under the table
  gives the change against each baseline copy (vs A, vs A2), so you can see
  whether one copy drove it. v1 downgraded those rows too; see "Positive
  control" for why that changed.
- **Incomplete rounds are skipped.** If one of an arm's two mirrored legs lacks
  a benchmark or metric, that round is dropped for that comparison. Using one
  leg alone would let drift through. The summary lists the skipped counts.
- **Which metric is steadier depends on the platform.** CPU excludes server and
  network time, so it isolates client-side work. For msodbcsql it covers the
  whole msodbcsql process the same way.

## Design

- **Arms:** A is the baseline mssql-odbc, B is the candidate, A2 is the
  baseline again (the A/A control), and M is Microsoft ODBC at the version in
  `msodbcsql-version.txt`. Each leg is a separate harness process.
  - All arms use the candidate tree's harness and `parameter_array` write mode.
  - Every arm uses `PacketSize`, except M on Windows, which takes
    `Packet Size`, as in the regression runner.
- **Order:** within a round, each scenario runs a random ordering of the arms
  forward and then backward, for example `A2 B M A A M B A2`.
  - Every arm's two legs share the round's midpoint, so linear drift within a
    round cancels.
  - The ordering is a seeded shuffle per round; the seed is in the report
    header. An earlier fixed 8-round cycle let one arm run about 1.5% slow for
    a whole Windows run (200955), probably because periodic background work kept
    landing on that arm's slots.
- **Comparisons:** the baseline is pooled: all A and A2 legs of the round.
  - The change is B vs the pooled baseline.
  - The gaps are B vs M and the pooled baseline vs M.
  - The A/A control is A2 vs A. It shares no error with the change, and a
    baseline arm that drifts moves the change by only half as much.
  - Without the A/A arm, the baseline is A alone.
- **Statistic:**
  - A leg's value is its median over repetitions.
  - Per round: the difference between arms in mean log value.
  - Across rounds: the mean with a 95% Student-t interval, a two-sided t-test
    p, the MDE at 80% power, and how many rounds were faster.
- **Metrics:**
  - Wall time: the harness's manual time.
  - Whole-process CPU, read at exactly the boundaries each runner uses for its
    manual time. Setup, TRUNCATE/commit, validation and cleanup are excluded.
    - It covers every thread, including the driver's runtime threads, which
      Google Benchmark's `cpu_time` misses.
    - Linux reports milliseconds (`CLOCK_PROCESS_CPUTIME_ID`).
    - Windows reports megacycles (`QueryProcessCycleTime`), because
      `GetProcessTimes` only advances at the ~15.6 ms tick.
    - A Windows probe walks every thread of the process. It cost about 60 µs
      on the lab VMs (build 200735, where per-operation probes inflated
      `params` CPU per call to ~0.95 of wall and its legs by ~60%).
    - So runners that time operations one at a time (`params`, `orm`,
      `cursorfetch`, `connect`) read the probe once around the loop. Only
      clock reads sit between their operations.
    - `lobwrite` probes per operation, because its TRUNCATE and validation sit
      between operations, which take milliseconds each.

## Cherry-pick conflicts

The A/B logic lives in new files: `ab.sh`, `ab.ps1`, `src/ab_probe.hpp`,
`analyze-odbc-ab.py` and this file. Shared files carry only small hooks, placed
away from the scenario lists, the workload tables and the runner registration
loops. The commit tracks `main`'s harness. A perf branch far behind `main`
conflicts on `main`'s own harness changes, not on yours: one 64 commits behind
conflicted in `odbc_bench.cpp`. Rebase such a branch onto `origin/main` first.
If a cherry-pick still conflicts, keep both sides and re-apply the hook:

- **`run-benchmarks.sh` / `.ps1`:** three hooks each.
  - Source `ab.sh` / `ab.ps1` before `cleanup()` / the `SQL_SERVER` check.
  - Override the baseline after `baseline-commit.txt` is read.
  - Branch into `ab_main` / `Invoke-AbMeasurement` before the regression legs.
- **`odbc_bench.cpp`:**
  - In each runner: `cpu.begin()` just before the timed start,
    `cpu.end()` just after the timed end, and
    `metrics.process_cpu = cpu.total()` next to `metrics.total_seconds`. If
    your change moves a timing boundary, move the probes with it.
  - In each `preflight()` forwarder: the `ab::name_selected` early return.
  - A runner without the probes still works; it just reports no CPU rows.
- **`odbc_bench.hpp`:** the `process_cpu` field.
- **`benchmark_main.cpp`:** the `process_cpu` counter at the top of
  `set_counters`.
- **Pipeline YAMLs:** take this side.

## Invariants for changes to this mode

Check these when editing the A/B code, and when resolving a cherry-pick:

- **A metric's window equals the wall window.** The probes bracket the region
  that feeds `total_seconds`; a loop may only add the clock reads between
  operations. Ask of each runner:
  - Does untimed setup, validation or cleanup fall between `cpu.begin()` and
    `cpu.end()`?
  - Does a probe pair sit inside a loop of sub-millisecond operations?

  No unit test can see this. Review each runner, then confirm with an A/A run
  that CPU per call stays well below wall per call on Windows.
- **The change never shares its reference with the A/A control.** Compare B
  against the pooled baseline, never against A alone, when A2 exists. Test
  shape: a fixture in which every A leg runs slow; the change must move by half
  and the A/A row must be flagged.
- **A verdict-rule change bumps `VERDICT_LOGIC`** in `analyze-odbc-ab.py`, so
  every report records which rule produced it. A rule revised after seeing a
  result is validated only on that result until a later run uses it
  prospectively; say so where the change is recorded.
- **Orders are randomized per round, never a fixed cycle.** Mirroring cancels
  linear drift; randomization keeps periodic interference from becoming bias.
- **An arm counts in a round only when all of its mirrored legs carry the
  value.** Test shape: a fixture in which one leg loses a metric or a benchmark,
  and the remaining leg alone would show a large effect.
- **A benchmark that ran always keeps a summary row**, even with one round.
  Test shape: a one-round fixture that asserts the rendered row and its
  verdict.
- **`ab.sh` and `ab.ps1` are twins.** Arguments, defaults, arm orders, driver
  and keyword selection, manifest columns and when timestamps are taken change
  in both, in the same commit.

## Positive control

To show the mode detects a real change, scratch branch
`dev/theekshna/perf-measure-posctl` (never merged) added a 4 µs busy-spin to
every `SQLExecute` / `SQLExecDirectW` call in the candidate. Runs: Linux
[201038](https://dev.azure.com/SqlClientDrivers/mssql-rs/_build/results?buildId=201038)
(19 rounds) and Windows
[201039](https://dev.azure.com/SqlClientDrivers/mssql-rs/_build/results?buildId=201039)
(17 rounds), with `scenarios=latency+params+orm`,
`filter=exec_direct_select1+bind_1_int+django_get` and a 20-minute budget.

The rule was registered before the runs: each primary wall row must read
**regressed** after Holm on both OSes, with an interval that contains 4 µs ÷
the run's own baseline time per call.

| Run | Primary (wall) | Expected | Measured [95% CI] | v1 verdict | v2 verdict |
|---|---|---|---|---|---|
| Linux | `exec_direct_select1` | +1.93% | +1.97% [+0.64, +3.33] | **unreliable (A/A biased)** | regressed ⚠️ |
| Linux | `bind_1_int` | +2.61% | +2.74% [+1.45, +4.04] | regressed | regressed |
| Windows | `exec_direct_select1` | +1.98% | +2.56% [+1.77, +3.35] | regressed | regressed |
| Windows | `bind_1_int` | +2.86% | +2.07% [+0.97, +3.18] | regressed | regressed |

- **The control failed the v1 rule on Linux `exec_direct_select1`.** The
  estimate was right and Holm-significant (p = 0.006). But that run's second
  baseline copy came out 1.46% slow, and v1 downgraded every row whose A/A
  interval excluded 0.
- Across the first 11 A/B runs, the A/A interval excluded 0 in 3 of 80 rows
  (3.8%), which is the chance rate. So v1's downgrade fired on chance and cost
  about 5% power per row.
- **The verdict logic was revised to v2 after seeing that result.** Under v2,
  all 4 primaries detect the injected 4 µs. 7 of the 8 primary metric
  intervals (wall and CPU) contain the expected amount; Windows `bind_1_int`
  CPU read +2.95% [+1.99, +3.92] against +3.99%.
- Re-scored under v2:
  - the no-change runs 200953, 200994 and 200995 still read no change on
    every row;
  - the earlier Windows false positive 200955 is still downgraded, as "A/A
    larger than change".
- **v2 is validated only on these runs.** The first runs to use it
  prospectively are those for perf items 1 and 2.

## Noise floor

A/A-only sanity runs: candidate and baseline were the same driver code built
twice. These ran before the msodbcsql arm, the pooled baseline and the
randomized order existed, so their A/B intervals are a little wider than the
current design gives.
Runs: Linux [200734](https://dev.azure.com/SqlClientDrivers/mssql-rs/_build/results?buildId=200734) (18 rounds, commit `2fb762d2`) and Windows [200762](https://dev.azure.com/SqlClientDrivers/mssql-rs/_build/results?buildId=200762) (17 rounds, commit `4cb81dcc`).
Settings: `scenarios=latency+params`, `filter=exec_direct+bind_1_int+bind_100_+bind_10_mixed`, 3 repetitions, a 30-minute budget, A/A on.
Every verdict was "no detectable change", including the 4 Holm-adjusted primaries.

Each cell is the A/A half-width / the MDE at 80% power.

| Benchmark | Linux wall | Linux CPU | Windows wall | Windows CPU |
|---|---|---|---|---|
| `latency/exec_direct_select1` | ±1.7% / 2.9% | ±1.5% / 1.8% | ±1.7% / 2.4% | ±2.2% / 5.0% |
| `latency/exec_direct_16k_text` | ±1.4% / 1.9% | ±2.5% / 3.0% | ±2.0% / 2.5% | ±3.2% / 4.8% |
| `param/bind_1_int_4b` | ±1.6% / 2.7% | ±1.2% / 2.2% | ±3.6% / 3.7% | ±3.5% / 3.9% |
| `param/bind_100_int_400b` | ±1.3% / 2.0% | ±0.9% / 1.7% | ±2.5% / 3.6% | ±3.5% / 3.4% |
| `param/bind_100_nvarchar20_4kb` | ±0.9% / 1.7% | ±1.3% / 1.4% | ±3.4% / 2.9% | ±4.1% / 3.8% |
| `param/bind_10_mixed_types_100b` | ±1.6% / 2.2% | ±2.6% / 3.3% | ±2.3% / 4.2% | ±2.5% / 4.1% |

- **Linux** matched the earlier `orm+latency` null run 200647 (±1.1–1.5% wall
  over 23 rounds).
- **Windows** was 2–4× noisier than null run 200678 on the same `latency`
  benchmarks (±1.0–1.2% wall and ±0.5–0.6% CPU over 22 rounds). The CPU window
  for `latency` did not change between the two, and CPU telemetry showed the
  same frequency and load. The cause is not established. Each run deploys a
  fresh VM, so expect the Windows floor to vary between runs and read it from
  your own run's A/A column.
- Run 200647 also gave the `orm` floor before the CPU-window change:
  ±1.5% wall on Linux and ±0.6–0.8% on Windows (200678).
- `orm/get_by_pk_1_row_c2_8b/django_get` with the current design, from the
  positive-control runs over 20 minutes (A/A half-width / MDE):

  | Run | Wall | CPU |
  |---|---|---|
  | Linux 201038 (19 rounds) | ±1.06% / 1.35% | ±2.58% / 2.13% |
  | Windows 201039 (17 rounds) | ±1.24% / 2.27% | ±1.15% / 2.57% |

  To resolve about 1% on it, budget 60 minutes or more.
- `fetch/lob_60k_c3_max/bound_rowset_64` (`lobfetch`), from the #1073
  measurement on `dev/theekshna/perf-measure-bound-plp-ab` (#1073 plus this
  commit at verdict logic v2, 30 rounds each, A/A half-width / MDE):

  | Run | Wall | CPU |
  |---|---|---|
  | Linux [201161](https://dev.azure.com/SqlClientDrivers/mssql-rs/_build/results?buildId=201161) | ±0.70% / 0.72% | ±0.72% / 0.76% |
  | Windows [201167](https://dev.azure.com/SqlClientDrivers/mssql-rs/_build/results?buildId=201167) | ±1.07% / 1.36% | ±1.02% / 1.27% |
- The MDE here is approximate per-row sensitivity: 80% power for one row at
  an unadjusted 5% level. A primary verdict also needs the Holm correction
  across all primary rows and the A/A checks, so it is less sensitive. In the
  worst case, where Holm tests at 5%/k, the effect a primary can detect is
  about this multiple of the per-row MDE (normal approximation; the A/A checks
  are not included):

  | Primary rows (k) | 1 | 2 | 4 | 6 | 8 |
  |---|---|---|---|---|---|
  | Multiple of the MDE | 1.0× | 1.1× | 1.19× | 1.24× | 1.28× |
- To detect a 1% effect on a primary, aim for a per-row MDE well below 1%,
  for example 0.8% with 4 primaries. That takes roughly (MDE/target)² times as
  many rounds, or a tighter `filter` with more `repetitions`.

**Not covered:**
- Instruction counts: Azure perf VMs do not reliably expose the PMU.
- Profiling.
- Linux and Windows are separate runs and are never pooled.