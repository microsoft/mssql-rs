# MARS ON/OFF gate

The same-candidate gate in the perf lab compares MARS ON with MARS OFF on one
driver build (see [Same-candidate MARS](../README.md#same-candidate-mars-and-the-pr-smoke-invocation)).
It decides each workload from adjacent ON/OFF pairs, 4 at a time and at most 12,
against a 5% margin ([Sequential decision](#sequential-decision)).

MARS also changes what SQL Server does. Every request passes through its
`[MC-SMP]` session layer, and SQL Server grants a client 4 packets of send
credit and acknowledges every 2
([`MC-SMP 3.1.3.1`](../../docs/protocols/spec-ambiguities.md#mc-smp-3131--31523--receive-window-wider-than-the-initial-four-packets)).
When that server-side cost alone is above 5% of a workload's time, no driver
change can pass the gate. An **allowance** raises the threshold for one
workload on one host, by SQL Server's measured share.

`mars-gate-allowances.json` lists the allowances. The comparator
(`.pipeline/scripts/compare-odbc-benchmarks.py`) applies them and rejects a
file that breaks any rule below.

## Sequential decision

A pair is an OFF leg and an ON leg of one scenario, run back to back, each the
median of 5 samples; ON runs first in every other pair. For a workload with *n*
pairs, *x* is the natural logarithm of each pair's ON/OFF ratio, and the limit
is ln(1 + allowance), with the workload's allowance or 5%.

| Quantity | Definition |
|---|---|
| *m*, *s* | Mean and sample standard deviation (*n* − 1) of *x* |
| *t* | One-sided 90% Student t quantile with *n* − 1 degrees of freedom: 1.638 at 4 pairs, 1.415 at 8, 1.363 at 12 |
| Bounds | *m* − *t*·*s*/√*n* and *m* + *t*·*s*/√*n*: one-sided 90% bounds on the geometric-mean ratio, which together form an 80% interval |

1. Every selected scenario runs 4 pairs.
2. A workload **fails** when its lower bound is above the limit, and **passes**
   when its upper bound is below it.
3. Otherwise its whole scenario runs 4 more pairs, and step 2 is repeated on all
   of the workload's pairs, at 8 pairs and then at 12.
4. At 12 pairs, a workload still undecided fails when its **median** pair ratio
   is above 1 + allowance, and passes otherwise ([the cap](#the-12-pair-cap)).
5. When all of a workload's pair ratios are exactly equal, which only synthetic
   data produces, the common ratio decides: exactly at the allowance passes.

A workload keeps the verdict of the stage that decided it. When another workload
extends its scenario, its later pairs are kept in `comparison.json` as evidence
and do not count. Ratios are exact decimal quotients of the medians, and every
comparison with the limit is strict: a bound or median exactly at it does not
fail.

### Why not 3 of 4 pairs

The gate used to fail a workload whose ON median exceeded its OFF median by more
than the allowance in at least 3 of 4 pairs. That count ignores how far each
pair is from the allowance, and 4 pairs are too few for the noisier workloads.
Over the 174 results of official builds 197158, 197248, 197344, 197359, 197459
(Windows) and 197460 (Linux), the standard deviation of ln(pair ratio) has a
median of 1.7% but a 95th percentile of 6.4%. `fetch/wide_40k_c600_fixed`
ranged from 2.2% to 11.2% between those builds, and in 197460 the parameter,
Django and `select1` workloads had 5.1–7.8%.

The tables give the probability that a workload fails by its true ON/OFF ratio,
with a 5% allowance; 1.05 is exactly at the allowance. Each cell simulates 40,000
workloads whose ln(pair ratio) is ln(true ratio) plus noise:

- **Normal:** Gaussian, with the given pair SD.
- **t3:** Student t with 3 degrees of freedom, scaled to the pair SD: heavy tails.
- **Contaminated:** Gaussian, but each pair, with probability 1/4, has 4 times
  the SD.
- **Disturbed round:** Gaussian, plus ±ln 1.5 on one of the first 4 pairs, as
  when one leg of a round runs 50% slow for every workload of a scenario. In lab
  run P9, the round-2 `params` ON leg was 48–68% slower for all five workloads.

This rule, with the mean number of pairs used in brackets:

| Noise | Pair SD | 1.00 | 1.03 | 1.05 | 1.07 | 1.10 | 1.15 |
|---|---:|---:|---:|---:|---:|---:|---:|
| Normal | 2% | 0.0% [4.0] | 0.3% [5.8] | 49.6% [10.0] | 99.6% [5.9] | 100% [4.0] | 100% [4.0] |
| Normal | 5% | 0.3% [5.7] | 13.3% [8.8] | 49.9% [9.9] | 85.8% [8.9] | 99.6% [5.9] | 100% [4.2] |
| Normal | 11% | 10.3% [8.5] | 30.3% [9.7] | 49.7% [10.0] | 69.2% [9.7] | 89.1% [8.7] | 99.1% [6.4] |
| t3 | 2% | 0.0% [4.1] | 0.0% [5.1] | 50.2% [10.0] | 100% [5.1] | 100% [4.1] | 100% [4.0] |
| t3 | 5% | 0.0% [5.1] | 4.4% [8.1] | 50.2% [10.0] | 95.1% [8.1] | 100% [5.2] | 100% [4.2] |
| t3 | 11% | 2.7% [7.6] | 21.1% [9.6] | 49.8% [10.0] | 77.8% [9.6] | 96.8% [7.7] | 99.9% [5.5] |
| Contaminated | 2% | 0.0% [5.0] | 1.9% [7.5] | 50.3% [10.1] | 97.9% [7.6] | 100% [5.1] | 100% [4.2] |
| Contaminated | 5% | 1.6% [7.5] | 18.7% [9.5] | 50.4% [10.1] | 80.6% [9.5] | 97.9% [7.6] | 99.9% [5.6] |
| Contaminated | 11% | 15.9% [9.4] | 34.3% [10.0] | 49.9% [10.1] | 65.7% [10.0] | 83.4% [9.4] | 96.6% [8.0] |
| Disturbed round | 2% | 0.0% [9.8] | 0.5% [11.2] | 50.1% [12.0] | 99.4% [11.3] | 100% [9.8] | 100% [8.1] |
| Disturbed round | 5% | 0.5% [9.7] | 15.3% [11.0] | 50.2% [11.5] | 84.3% [11.0] | 99.4% [9.7] | 100% [8.4] |
| Disturbed round | 11% | 12.2% [9.8] | 32.1% [10.3] | 50.1% [10.4] | 67.0% [10.4] | 86.6% [9.9] | 98.4% [8.7] |

3 of 4 pairs, which always uses 4:

| Noise | Pair SD | 1.00 | 1.03 | 1.05 | 1.07 | 1.10 | 1.15 |
|---|---:|---:|---:|---:|---:|---:|---:|
| Normal | 2% | 0.0% | 1.7% | 31.1% | 85.9% | 100% | 100% |
| Normal | 5% | 1.7% | 12.6% | 31.6% | 55.3% | 85.7% | 99.3% |
| Normal | 11% | 10.9% | 21.5% | 30.8% | 42.3% | 59.0% | 81.4% |
| t3 | 2% | 0.0% | 0.4% | 31.3% | 94.6% | 99.9% | 100% |
| t3 | 5% | 0.3% | 6.7% | 31.5% | 68.4% | 94.6% | 99.6% |
| t3 | 11% | 5.1% | 16.8% | 31.3% | 48.4% | 72.5% | 92.3% |
| Contaminated | 2% | 0.1% | 3.9% | 31.7% | 76.5% | 96.7% | 99.3% |
| Contaminated | 5% | 3.7% | 15.5% | 31.1% | 50.8% | 76.3% | 94.2% |
| Contaminated | 11% | 13.7% | 23.6% | 31.2% | 40.1% | 52.8% | 72.5% |
| Disturbed round | 2% | 0.0% | 4.0% | 31.2% | 74.1% | 98.5% | 100% |
| Disturbed round | 5% | 3.8% | 16.3% | 31.3% | 49.6% | 74.2% | 94.8% |
| Disturbed round | 11% | 14.4% | 23.9% | 31.6% | 38.9% | 51.7% | 69.7% |

The sequential rule catches a regression of 7% or more far more often under every
noise model. With a pair SD of 2% it also fails a 3% change less often (at most
1.9%, against up to 4.0%), and at 5% about as often (4.4–18.7%, against
6.7–16.3%). For the noisiest workloads it trades some false failures just under
the allowance for that power: at an 11% pair SD it fails a 3% change 21–34% of
the time, against 17–24%.

Replaying the first 4 pairs of stored runs through the comparator's planner,
with the shipped allowances:

| Run | Host | Pass | Fail | Extend | Failed 3 of 4 |
|---|---|---:|---:|---:|---:|
| Build 197158 | Windows | 15 | 4 | 10 | 4 |
| Build 197248 | Windows | 19 | 4 | 6 | 7 |
| Build 197344 | Windows | 18 | 1 | 10 | 3 |
| Build 197359 | Windows | 19 | 3 | 7 | 7 |
| Build 197459 | Windows | 25 | 0 | 4 | 1 |
| Build 197460 | Linux | 16 | 1 | 12 | 2 |
| Lab P4 | Windows | 23 | 2 | 4 | 3 |
| Lab P5 | Windows | 20 | 1 | 7 | 3 |
| Lab P6 | Windows | 24 | 0 | 4 | 1 |
| Lab P7 | Windows | 26 | 0 | 2 | 0 |
| Lab P8 | Windows | 21 | 0 | 7 | 0 |
| Lab P9 | Windows | 21 | 0 | 7 | 1 |
| Lab P9, Microsoft ODBC | Windows | 10 | 0 | 4 | 1 |
| **Total** | | **257** | **16** | **84** | **33** |

Every workload that fails at 4 pairs also failed 3 of 4. The other 17 failures
under 3 of 4 extend instead, among them build 197459's
`fetch/wide_40k_c600_fixed` (bounds 1.007–1.210) and lab run P9's
`param/bind_1000_int_4kb`, whose disturbed round 2 left bounds of 0.978–1.438.

### The 12-pair cap

At 12 pairs the median pair decides. This is a heuristic, not a
confidence-backed verdict: a workload that reaches the cap is close to its
allowance, where either verdict is within the noise (under Gaussian noise, 62%
of the workloads exactly at the allowance reach it). The median keeps one
disturbed round from deciding such a workload; the geometric mean, which the
bounds use, does not:

| Noise | Pair SD | Cap decided by | 1.00 | 1.03 | 1.07 | 1.10 |
|---|---:|---|---:|---:|---:|---:|
| Disturbed round | 2% | Median | 0.0% | 0.5% | 99.4% | 100% |
| Disturbed round | 2% | Mean | 0.2% | 49.5% | 50.3% | 99.3% |
| Disturbed round | 5% | Median | 0.5% | 15.3% | 84.3% | 99.4% |
| Disturbed round | 5% | Mean | 7.6% | 42.0% | 57.9% | 90.7% |
| Contaminated | 5% | Median | 1.6% | 18.7% | 80.6% | 97.9% |
| Contaminated | 5% | Mean | 5.1% | 24.4% | 75.1% | 94.1% |
| Normal | 11% | Median | 10.3% | 30.3% | 69.2% | 89.1% |
| Normal | 11% | Mean | 7.5% | 28.0% | 71.6% | 92.0% |

Under purely Gaussian noise the median costs a little, as the last two rows
show.

### Failing closed

- `run-mars-pairs.py` deletes the previous run's rounds, overlap leg and
  manifest before it measures. It plans each extension with the comparator's
  own code, on this run's round files only. It writes `run.json` last and
  atomically: the selected scenarios in order, each scenario's last round, the
  plan after each stage, the rule, and the allowances it planned with (a hash of
  the file's content, and the host). A run without `run.json` did not finish and
  cannot be compared.
- The comparator recomputes every stage from the round files and fails when:
  - a stage's plan or a scenario's last round differs from `run.json`;
  - a round file is missing or unexpected, or a scenario's rounds are not
    exactly 1–4, 1–8 or 1–12, as the plans require;
  - a leg has the wrong run, mode, round or position, or other workloads, work
    counters or settings than its scenario's first round;
  - its allowances or host differ from the ones the run planned with.
- A workload still undecided before 12 pairs, which only a run stopped early by
  `--max-pairs` leaves, is **inconclusive** and fails the gate.

### Cost

An extension re-runs the whole scenario in both modes, so every leg repeats the
first rounds' experiment: the same preflight and workload order. The harness
accepts Google Benchmark's `--benchmark_filter`, but a filtered leg would run
fewer workloads in a different order. Four more pairs of one scenario take
0.1–0.2 minutes for `write` and `pywrite`, 0.5–1.7 minutes for most scenarios,
2.1–2.4 for `getdata`, 3.1–3.5 for `params`, and 11 for `connect` on Windows
(leg timestamps of builds 197459 and 197460 and lab run P9). The first 4 rounds
took 15 minutes on Linux and 26 on Windows; extending every scenario to 12 pairs
would at most triple that.

### Lab options

- `--max-pairs 4` or `8` stops extending early; a workload still undecided is
  inconclusive.
- `--force-pairs 8` or `12` measures every scenario to that many pairs, to check
  whether later pairs differ systematically from the first 4. Each workload's
  verdict still comes from the stage that decided it.

## Allowance rules

- **Eligible cost.** Only time spent inside SQL Server, or waiting on SQL
  Server's protocol limits, and only as measured. Cost in the driver is never
  eligible: it is fixed instead.
- **SQL Server share.** For each pair:
  (mean ON SQL Server CPU − mean OFF SQL Server CPU) ÷ mean OFF wall time. The
  harness records SQL Server's CPU for every sample over the same timed
  intervals as that wall time, in two counters: CPU spent outside them, such as
  a write's untimed TRUNCATE, commits and validation query, would otherwise count
  against seconds that exclude it.
  `server_cpu_seconds` counts what the workers of its schedulers used, to the
  millisecond: statement execution, where SQL Server's per-request MARS cost
  shows. `server_process_cpu_seconds` counts every thread of its process, user
  and kernel time, which includes the socket I/O the schedulers do not count,
  where `[MC-SMP]` framing and flow control cost SQL Server most; it advances in
  clock ticks (15.6 ms on Windows), so it describes only samples of half a second
  or more. Every allowance names its `share_counter`, and its section explains
  why its cost shows in that counter: there is no default. Both count all of
  SQL Server, which on the perf hosts runs only the benchmark. Means, not
  medians, because SQL Server reports that CPU in whole milliseconds and
  averaging the samples averages out the rounding. Where SQL Server waits rather
  than computes (a protocol limit), the workload's section explains how the share
  was measured instead.
- **Need.** A workload has an allowance on a host only while SQL Server's cost
  alone exceeds the budget there: its SQL Server share, the median of a run's
  pair shares as the report shows it, is above 5 points in a derivation run or
  in the latest official run on that host. Within the budget SQL Server leaves
  the driver room, and a larger margin would only hide a driver regression.
- **Allowance.** `allowed_percent` = 5 + the largest pair share of the
  derivation run, rounded up to a whole percent, and at most 25%. A basis that
  pools several runs on one host is the largest pair share across all of their
  pairs. A share below 2 points gets no allowance.
- **Evidence.** Each measured allowance cites its derivation run (lab log or
  pipeline build) and the commit it measured. The workload's section below
  explains the mechanism.
- **Microsoft ODBC.** Microsoft ODBC Driver 18's MARS ON/OFF ratio on the same
  workload is recorded as context only. It is never the basis.
- **Hosts.** Allowances are per host OS (`windows`, `linux`), each from that
  host's own runs. A value carried over from another host until measured is
  marked `provisional` and reported as such.
- **Protocol wait.** A wait for SQL Server's `[MC-SMP]` send credit costs SQL
  Server little CPU, so no share describes it. The native gate prices such waits
  with a model instead, and holds the client to its recorded allocations
  ([protocol wait](../../mssql-tds-bench/perf-lab/mars-gate-policy.md#protocol-wait)).
  This comparator accepts only SQL Server CPU allowances, and no workload here
  needs that class: `write/stream_varbinary_1mb/insert_putdata` is decided within
  the 25% cap.

## When to re-derive

- The perf host's SQL Server version changes.
- A workload changes: catalog id, data, operation count or packet size.
- The driver's MARS I/O model, receive window or ACK policy changes.
- The harness changes what a share measures.
- The report warns that a measured share is more than 2 points above an
  allowance's basis.

A re-derivation can only lower an allowance or remove it unless a section
explains the new cost. An allowance is removed when its share falls below 2
points or it no longer meets the need.

## File format

```json
{
  "policy": "mars-gate-policy.md",
  "allowances": {
    "<benchmark id>": {
      "policy_section": "<anchor of this workload's section below>",
      "share_counter": "server_process_cpu_seconds",
      "windows": {
        "sql_server_share_percent": 8.1,
        "allowed_percent": 14,
        "evidence": "<derivation run and commit>"
      },
      "linux": { "sql_server_share_percent": 8.1, "allowed_percent": 14, "provisional": true }
    }
  }
}
```

`share_counter` is required: `server_cpu_seconds` or `server_process_cpu_seconds`.

The comparator rejects:

- a workload the run's catalog does not pair;
- an `allowed_percent` that is not 5 plus the share, rounded up, or 25 when
  that is more;
- a share below 2 points;
- a missing `share_counter`, or one other than the two counters above;
- a `policy_section` with no heading in this file;
- a measured entry with no `evidence`;
- a host other than `windows`, `linux` or `macos`.

## Allowances

Each entry below is derived from the ODBC lab runs on `c236ead6`, the first
whose counters cover only each sample's timed intervals: Windows 198795
(`2326`, SQL Server 2025 17.0.1000.7) and Linux 198794 (`2325`, SQL Server 2022
16.0.4335.5), both on 2026-12-11. The 33 KB `pywrite` insert's entry comes from
Windows 198886 (`2326`, the same server, 2026-12-11) on `f7704852`, which adds
6/7's later MARS changes. The earlier entries came from lab run P9 and official
runs 197459 and 197460 (2026-12-07), whose counters also covered each sample's
untimed TRUNCATE, commits and validation query.

### SQL Server statement CPU

`write/insert_2000_c3/executemany` and
`write/insert_1000_rows_c3_33kb/prepare_bind_execute` on Windows. Until 198795,
`write/insert_1000_rows_c10_128kb/prepare_bind_execute` had an allowance too.

SQL Server spends more CPU executing each of these inserts when the request
arrives on a MARS session. In the lab, statement CPU per `executemany`
execution (`sys.dm_exec_query_stats.total_worker_time`) rose 12–13% with MARS
for this driver under either of its I/O models, and 14% for Microsoft ODBC
Driver 18. The extra time is in SQL Server's query modules (`sqllang`,
`sqlmin`), not in its kernel time, and thread wake-ups between the two
processes barely change (ETW). A sample takes 13–22 ms, too short for
`server_process_cpu_seconds`, so the share is from `server_cpu_seconds`.

That counter reads whole milliseconds, where each sample's timing starts and
stops. Over a leg's 5 samples a pair's share therefore moves in steps of 1 ms,
about 1.6 points at 13 ms a sample, and the rounding alone gives it a standard
deviation of about 2 points. On the 33 KB insert SQL Server's worker is busy for
most of each sample, 11–14 ms of 13–14 ms in both modes, so its CPU is the
sample's critical path, but a single run's median share resolves that cost only
roughly: it rose from one step in 198795 to four in 198886. #1014 tracks
lengthening these samples so that the counter resolves it.

| Workload | Run | ON/OFF median | Pair shares | SQL Server share | Allowed |
|---|---|---:|---|---:|---:|
| `executemany` | Windows, 198795 | +7.0% | 4.6, 7.4, 4.6, 5.4 | 5.03 | 13% |
| | Windows, 198886 | +5.0% | −20.5, 5.4, 4.5, 6.3 | 4.94 | |
| | Linux, 198794 | +3.1% | 26.4, 1.0, 2.9, 2.0 | 2.41 | none |
| `prepare_bind_execute`, 33 KB | Windows, 198795 | +6.4% | 1.5, 1.5, 1.6, 4.6 | 1.56 | |
| | Windows, 198886 | +6.6% | 6.1, 3.1, 6.3, 7.9 | 6.21 | 13% |
| | Linux, 198794 | +3.1% | 3.1, 6.4, 3.1, 1.6, 1.6, 3.2, 1.6, 0.0 | 2.32 | none |
| `prepare_bind_execute`, 128 KB | Windows, 198795 | +4.2% | 3.8, 1.3, 5.2, 6.4 | 4.48 | none |
| | Windows, 198886 | +4.6% | 3.8, 3.9, 5.2, 5.2, 2.5, 3.9, 5.1, 2.6, 5.0, 5.1, 5.1, 13.9 | 5.03 | |
| | Linux, 198794 | +2.0% | −1.3, 0.0, 1.3, 9.1 | 0.65 | none |

Microsoft ODBC Driver 18, for context, in lab run P9: +6.4%, +6.7% and +5.4%.

Windows: `executemany` meets the need in 198795, at a median share of 5.03, so
its allowance falls from 16% to 13%. The `pywrite` inserts' earlier bases, 9.6
and 9.0, came from counters that also covered CPU outside the timed calls. The
33 KB insert takes 6.4–6.6% longer with MARS, close to Microsoft ODBC's +6.7% in
P9. Over the calls alone its median share was 1.56 in 198795 and 6.21 in
198886, which meets the need, so its allowance is 13%, from 198886's largest
pair share, 7.87. The 128 KB insert takes 4.2–4.6% longer and passes against 5%
(in 198886 at the 12-pair cap), so it has none, although 198886's median share,
5.03, would meet the need: a larger margin would only hide a driver regression.

Linux: 198794 measured median shares of 0.65–2.41, and all three inserts passed
against 5%, so none has a Linux allowance ([need](#allowance-rules)).

### SMP flow control on streamed parameters

`write/stream_varbinary_1mb/insert_putdata`.

The 1 MiB parameter, streamed with `SQLPutData`, crosses as 65 packets of
16 KB. Without MARS, TCP keeps most of them in flight while SQL Server stores
them. On a MARS session SQL Server grants the client four packets of credit and
acknowledges every second packet
([`MC-SMP 3.1.3.1`](../../docs/protocols/spec-ambiguities.md#mc-smp-3131--31523--receive-window-wider-than-the-initial-four-packets)),
so the two sides take turns: SQL Server receives each packet separately and
sends an ACK for every second one. In the lab, with MARS on, SQL Server's
threads readied each other 3.6 times as often (ETW), its kernel time grew by
about 1 s per 5 samples, and its waits for client data (`ASYNC_NETWORK_IO`)
grew from 0.11 to 0.56 s per 5 samples for this driver and from 0.02 to 0.37 s
for Microsoft ODBC. That work is socket I/O on SQL Server's preemptive threads,
which `server_cpu_seconds` does not count (+3.6% there at most), so the share
is from `server_process_cpu_seconds`; a sample takes 0.77 s, about 50 clock
ticks.

| Driver, run | ON/OFF median | Pair shares | Allowed |
|---|---:|---|---:|
| This driver, Windows 198795 | +12.5% | 21.8, 10.7, 6.3, 4.7 | 25% (cap) |
| This driver, Linux 198794 | +13.6% | 73.9, 28.5, 31.5, 34.3, 33.2, 30.0, 26.4, 31.7 | 25% (cap) |
| Microsoft ODBC, Windows P9, context | +9.3%, 4 of 4 pairs over 5% | 12.4, 15.2, 19.4, 12.3 | — |

With MARS on, the two drivers take the same time: 820 and 815 ms a sample in
lab run P8. `write/stream_nvarchar_1mb/insert_putdata`, whose client-side
conversion overlaps the waits, takes less time with MARS (geometric means: −4.9%
on Windows, 0.0% on Linux) and needs no allowance.

On Linux the protocol costs more: the workload took 13.6% longer with MARS
(median pair), at a median share of 31.6 points, against 12.5% and 8.5 on
Windows. Each basis is its run's largest pair share: 21.8 on Windows, and on
Linux 73.9, from its first pair. MARS on runs first in that pair and takes the
scenario's warm-up: 1.370, against 1.096–1.144 and shares of 26.4–34.3 for the
other 7 pairs. The Linux lab on `81d0a612` (198610) peaked on its first pair
too. Both allowances stop at the 25% cap, which still covers the measured cost:
the upper bounds of the pairs are +15.2% on Windows and +19.8% on Linux.
