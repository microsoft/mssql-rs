# MARS ON/OFF gate

`native-perf pairs full` (see [Running locally](../README.md#running-locally))
compares MARS ON with MARS OFF on one build of this driver. Each suite measures a
screening pair of every workload, then 4 more pairs of each workload whose
screening pair exceeded its limit. 3 of those 4 over the limit confirm a
regression; the screening pair does not vote. Without an allowance, a pair
exceeds its limit when MARS ON takes more than 5% longer than MARS OFF
(`BENCH_REGRESSION_RATIO`, 1.05).

MARS also changes what SQL Server does, and when that cost alone is above 5% of
a workload's time, no driver change can pass the gate. An **allowance** raises
one workload's limit on one host by a cost measured, or predicted, on SQL
Server's side. `mars-gate-allowances.json` lists them. `native-perf` checks the
file in every scope, so a PR's smoke run rejects a broken one, and applies it
only in `full`. Each allowance is derived from the 5% budget, so a run with
another `BENCH_REGRESSION_RATIO` fails while one applies. The ODBC gate's
[policy](../../mssql-odbc-bench/perf-lab/mars-gate-policy.md#allowance-rules)
sets the shared rules; this file states the native gate's.

## Decision

- Every comparison with a limit is strict and exact: times are compared as the
  shortest decimals that round-trip, as the ODBC comparator compares them, so a
  pair exactly at its limit passes.
- `mars-results.json` records each pair's limit, whether it was exceeded and
  why (`time`, `allocations` or `bytes`) and the allowance applied, and for the
  run the allowances file, the host and whether they applied.
- A pair that lacks the evidence an allowance needs fails the run: the counter
  a SQL Server CPU allowance names, or a protocol-wait allowance's model facts,
  probe or allocation counts.

## SQL Server CPU

The default class, `server_cpu`, follows the ODBC rules for the eligible cost,
the need, `allowed_percent`, the evidence and the hosts. The share is measured
differently: after Criterion measures a workload, a separate pass runs it at
least 3 times and for at least 2 seconds, between two reads of SQL Server's
counters on a monitor connection with MARS off. For each pair:
(ON SQL Server CPU − OFF SQL Server CPU) ÷ OFF wall time, per iteration of those
passes. Only the `mars_workloads`, `prepared_params`, `packet_size_sensitivity`,
`fetch_large_encrypted` and `*/decode` workloads run the pass. The report shows
the median share of both counters, which see different costs:

- `server_cpu_seconds`, SQL Server's schedulers' workers: statement execution,
  to the millisecond. It misses the socket I/O on SQL Server's other threads,
  and the workers' own CPU per iteration can fall with MARS on, so this share
  can be negative.
- `server_process_cpu_seconds`, its whole process: the workers and that socket
  I/O, where `[MC-SMP]` framing and flow control cost SQL Server most. On
  Windows it advances in clock ticks, so even a 2-second pass is noisy.

In lab runs 198608 (Linux) and 198609 (Windows) on `81d0a612`,
`mars_workloads/big_send`'s median shares were −5.2 and −0.2 on the workers and
+75.5 and +30.7 on the process: on Linux its workers' part of SQL Server's CPU
fell from 0.94 to 0.50 with MARS on. On Windows, `scalars/decode`'s pair shares
ranged from +7.6 to +10.9 on the workers and from +5.3 to +18.6 on the
process, and in 10 of the run's 56 passes the process counted less CPU than its
workers, which none of the Linux run's 72 did. So, unlike the ODBC gate, which
defaults to the workers' counter for its 13–22 ms samples, this gate has no
default: every `server_cpu` entry names its `share_counter`, and its section
explains why its cost shows there. Express and LocalDB report no scheduler CPU,
so only `server_process_cpu_seconds` is measured there. The report warns when a
workload's median share in its entry's counter is more than 2 points above its
allowance's basis.

## Protocol wait

The class `protocol_wait` is for waits for SQL Server's `[MC-SMP]` send credit.
SQL Server grants a MARS session 4 packets of credit and acknowledges every 2
packets it retrieves
([`MC-SMP 3.1.3.1`](../../docs/protocols/spec-ambiguities.md#mc-smp-3131--31523--receive-window-wider-than-the-initial-four-packets)),
so a request of *P* packets waits for ⌈(*P* − 4) ÷ 2⌉ of its round trips.
SQL Server paces those waits and spends little CPU on them, so a share cannot
describe them, and they can exceed the 25% cap.

- **Model.** `send_window`: a request of *b* bytes after its `ALL_HEADERS`,
  a SQL batch's UTF-16 text (`MS-TDS 2.2.6.7`) or an RPC's procedure, options
  and parameters (`MS-TDS 2.2.6.6`), is *P* = ⌈(22 + *b*) ÷ (packet size − 8)⌉
  packets: its `ALL_HEADERS` holds one transaction descriptor header
  (`MS-TDS 2.2.5.3.2`) and each packet an 8-byte header (`MS-TDS 2.2.3.1`). The
  workload's MARS ON leg records its negotiated packet size and *b*
  (`request_bytes`): `big_send` its text, `prepared_params/nvarchar_1000` the
  size of its `sp_execute`, which a test measures on the wire.
- **Budget.** A pair exceeds its limit when MARS ON takes more than
  MARS OFF × 1.05 plus the predicted waits, each priced at one round trip of its
  suite's probe in the same pair, `mars_workloads/tiny_cmd` or, for the
  prepared workloads, `prepared_execute`: its MARS ON time, but at most its
  MARS OFF time × 1.05 and at most the host's `round_trip_probe_ceiling_ns`.
  The budget never uses the workload's own MARS ON time, so re-deriving it
  cannot absorb a regression of the workload. There is no cap. A probe keeps its
  own verdict: pricing a wait gives it no allowance.
- **Allocation ratchet.** Each host's entry records the derivation run's largest
  ON−OFF allocations and KiB per iteration, which the `mars_workloads` and
  `query_prepared` benchmarks count on every thread, the driver's tasks
  included, in a pass after Criterion's: only `native-perf` builds them with
  the counting allocator, which counts nothing while Criterion measures. A pair
  also exceeds its limit when either delta is more than 3% above the recorded
  one, or one allocation or KiB when that is more.
- **Ceiling.** The derivation run's largest MARS ON time of the probe. A slower
  probe raises the price of a wait only up to its own MARS OFF time × 1.05 and
  the ceiling: one slowed by MARS alone to what its own gate admits, and one
  slowed in both modes to the ceiling.

### What the guards catch

The budget is loose. One round trip of the probe is a whole request, about 4.3
times one window cycle: `tiny_cmd` took 219 µs with MARS on against a cycle of
51 µs on Linux (lab run 198421: `big_send`'s 3.29 ms more with MARS, over 64
waits), and 195 µs against 45 µs on Windows (198422). So the waits add about
275% of `big_send`'s MARS OFF time to its budget on Linux and 285% on Windows,
and the time check fails it only above 3.8 to 3.9 times its MARS OFF time.

`prepared_params/nvarchar_1000` is bounded loosely too. In its derivation runs,
198739 and 198740, its `sp_execute` waited twice, and `prepared_execute`'s
clamped round trip, 143.5 to 150.1 µs on Linux and 115.0 to 122.4 µs on Windows,
priced those waits at limits of 1.56 to 1.61 and 1.49 to 1.52 times its MARS OFF
time of about 545 and 518 µs, against measured ratios of 1.160 to 1.215 and 1.156
to 1.338. About 210 µs per iteration of client cost that allocates nothing would
pass on Linux, and about 85 µs on Windows. In 198608 and 198609 the same waits
were priced at 1.59 to 1.61 and 1.48 to 1.52.

The allocation ratchet is the tight guard: an extra allocation per packet, or an
extra copy into a new buffer, fails it in every pair. It does not see work that
allocates nothing, such as a copy into a reused buffer, more CPU, or a longer
wait. In this gate only the loose budget bounds that. The ODBC labs'
`write/stream_varbinary_1mb/insert_putdata` guards the same `[MC-SMP]` send path
at the 25% cap, in a separate pipeline on the same revisions; this gate does not
check its result. Full runs also record the client's own CPU per pair
(`client_cpu_percent`), reported and not gated, to measure whether a client CPU
ratchet could hold that class. In the derivation runs, that share spread 1.9
points across `big_send`'s 5 pairs and 2.5 across `nvarchar_1000`'s on Linux,
and 36.3 and 12.5 on Windows ([send credit](#send-credit-on-large-requests)).

The ratchet and the ceiling change only with an edit of this policy that cites
its evidence. They are never re-derived automatically.

## When to re-derive

As for the ODBC gate: when the perf host's SQL Server version changes, a
workload changes (ID, data, operation count or packet size), the driver's MARS
I/O model, receive window or ACK policy changes, or the report warns of drift.
A re-derivation can only lower an allowance, or remove it, unless this policy
explains the new cost.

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
      }
    },
    "mars_workloads/big_send": {
      "policy_section": "<anchor of its section below>",
      "class": "protocol_wait",
      "model": "send_window",
      "round_trip_probe": "mars_workloads/tiny_cmd",
      "linux": {
        "allocations_delta_per_iteration": 145.0,
        "kib_delta_per_iteration": 1625.4,
        "round_trip_probe_ceiling_ns": 219000.0,
        "evidence": "<derivation run and commit>"
      }
    }
  }
}
```

`class` is optional; without it an entry is `server_cpu`. `native-perf` rejects:

- every entry the ODBC comparator rejects, for a `server_cpu` entry;
- a `server_cpu` entry without a `share_counter`;
- a workload the gate does not pair;
- a `protocol_wait` entry without the `send_window` model, outside a suite that
  counts allocations, or whose probe is not its suite's round-trip probe
  (`mars_workloads/tiny_cmd` or `prepared_execute`), or has an allowance itself;
- a `protocol_wait` host entry without both recorded deltas and a positive
  ceiling;
- the fields of one class in an entry of the other.

## Allowances

Each entry below is derived from the TDS lab runs on `9bcca847`, both from clean
sources: Linux 198739 (`2294`, SQL Server 2022 16.0.4335) and Windows 198740
(`2298`, SQL Server 2025 17.0.1000), each from its screening pair and its 4
confirmation pairs. `mars-gate-derivations.json` keeps those pairs as the runs
recorded them, and a unit test replays them through these entries: each basis,
ratchet and ceiling must follow from them, rounded up, and every pair must pass.
A new or re-derived entry adds its pairs there.

### Send credit on large requests

`mars_workloads/big_send` and `prepared_params/nvarchar_1000`, `protocol_wait`
on both hosts.

Each request is larger than the 4 packets of credit SQL Server grants a MARS
session, so it waits for SQL Server's acknowledgements
([protocol wait](#protocol-wait)). `big_send`'s 1,048,602-byte batch is 132
packets of 8,000 bytes and waits 64 times. `nvarchar_1000`'s `sp_execute`,
52,015 bytes as a test measures it on the mock's wire, is 7 packets and waits
twice. SQL Server spends little CPU while it paces those waits: on Linux its
workers did less per iteration with MARS on (median shares −4.80 and −5.55) and
its process more (+79.20 and +30.15), for the socket I/O of each
acknowledgement. Neither share describes the waits.

| Workload, host (run) | ON/OFF | ON−OFF allocations, KiB | Probe ceiling | Limit with the waits |
|---|---|---|---:|---|
| `big_send`, Linux (198739) | 1.526–1.565 | 2.00–2.05, 0.146–0.151 | 202.4 µs | 3.57–3.59 |
| `big_send`, Windows (198740) | 1.722–1.792 | 2.90–3.00, 2.313–2.325 | 190.5 µs | 3.78–3.84 |
| `nvarchar_1000`, Linux (198739) | 1.160–1.215 | 2.01–2.03, 0.908–0.911 | 163.4 µs | 1.56–1.61 |
| `nvarchar_1000`, Windows (198740) | 1.156–1.338 | 2.06–2.21, 1.024–1.041 | 122.7 µs | 1.49–1.52 |

The ratchet records the largest deltas, and the ceiling the probe's largest MARS
ON time. Neither run confirmed `mars_workloads/tiny_cmd`, so only its screening
pair measured it; `prepared_execute` ran in all 5 pairs. With these entries
every pair of a run measures the probe. The limits price each wait at the
probe's round trip in the same pair, clamped to its MARS OFF time × 1.05 and the
ceiling: 202.4 and 190.5 µs for `big_send`, and 143.5–150.1 and 115.0–122.4 µs
for `nvarchar_1000`.

`prepared_execute` keeps its own verdict: 198740 confirmed it on Windows, at
1.035–1.086 in its confirmation pairs, as the client cost #1009 tracks, and it
has no allowance. The client's CPU, which the gate reports and does not decide
on, also grew with `[MC-SMP]` framing, TLS records and acknowledgements:
`big_send`'s by 30.9–32.9% of its MARS OFF time on Linux and 53.9–90.2% on
Windows, where its cycles grew by a median 258%, and `nvarchar_1000`'s by
17.0–19.6% and 17.4–30.0%. Windows's `big_send` client cost is left to
investigate after landing.

### SQL Server worker CPU on result streams

`fetch_large_encrypted/fetch_large_encrypted` and
`packet_size_sensitivity/4096` on Linux, and `scalars/decode` on Windows,
`server_cpu` from `server_cpu_seconds`.

Each streams a result that keeps one of SQL Server's workers busy: in their CPU
passes the workers used one CPU-second per second in both modes for the two
Linux workloads, and 0.87 to 0.90 for `scalars/decode`. With MARS on, that
worker does more per result, and a busy worker is the result's critical path,
so its extra CPU adds to the wall time almost one for one:
`fetch_large_encrypted`'s median share, 14.71 points, matches its ON/OFF median
of 1.147. SQL Server's process counter adds socket I/O on its other threads
(median 29.68 for `fetch_large_encrypted`), which runs beside the worker and
does not lengthen the result, so the share is from the workers' counter. Each
basis is the largest pair share, rounded up to a hundredth.

| Workload, host (run) | ON/OFF | Pair shares, workers | Median | Allowed |
|---|---|---|---:|---:|
| `fetch_large_encrypted`, Linux (198739) | 1.144–1.157 | 14.29, 14.71, 13.32, 16.81, 14.93 | 14.71 | 22% |
| `packet_size_sensitivity/4096`, Linux (198739) | 1.043–1.107 | 5.58, 7.87, 9.50, 8.75, 5.63 | 7.87 | 15% |
| `scalars/decode`, Windows (198740) | 1.096–1.144 | 12.23, 9.55, 9.04, 8.26, 10.88 | 9.55 | 18% |

`scalars/decode`'s client also worked harder with MARS on Windows: its CPU rose
by a median 29.7% of its MARS OFF time and its cycles by 52.1%, mostly beside
SQL Server's worker. The allowance covers SQL Server's share only; the client's
cost stays the driver's.

On Windows, `fetch_large_encrypted` took 1.044–1.077 times as long with MARS
(median 1.059) in 198740, but its workers' median share was 4.82 (pairs 7.05,
4.48, 5.17, 4.67, 4.82): within the 5% budget, so it has no Windows allowance
([need](../../mssql-odbc-bench/perf-lab/mars-gate-policy.md#allowance-rules)).
The point above the budget is the client's (its CPU +8.1%, median), a driver
residual like `prepared_execute`'s (#1009) and the read-ahead MARS defers
(#1000). The process counter's median, 5.47, would admit it, but the Linux run
shows the cost on the worker's critical path, so the counter stays the
workers'. `packet_size_sensitivity/4096` on Windows (1.018) and `scalars/decode`
on Linux (1.015) stayed within 5%.

### SMP socket I/O on prepared parameters

`prepared_params/float_1000` on Windows, `server_cpu` from
`server_process_cpu_seconds`.

Its `sp_execute` carries 1,000 `float` values in 13,015 bytes, as a test
measures it on the mock's wire: 2 packets of 8,000 bytes, inside the 4 packets
of credit, so it never waits for SQL Server. With MARS on, SQL Server's work
outside its workers grew: across 198740's 5 pairs its process used −0.01 to
0.05 CPU-seconds per second more than its workers with MARS off, and 0.05 to
0.16 with it on, while the workers did slightly less per call (median share
−1.60). That is the socket I/O of `[MC-SMP]` framing and acknowledgements, which
only the process counter sees, as for `big_send`, so the share is from
`server_process_cpu_seconds`.

| Run | ON/OFF | Pair shares, process | Median | Allowed |
|---|---|---|---:|---:|
| Windows, 198740 | 1.085–1.130 | 5.00, 5.06, 10.60, 11.95, 8.03 | 8.03 | 17% |

On Windows the process counter advances in 15.6 ms ticks, so each of a pass's
two readings per mode can be off by a tick: about ±1.6 points of share per pair
of 2-second passes. The median, 8.03, clears the 5-point need by more than that,
and all 5 pair shares are positive. The client's CPU rose by a median 2.9%
(cycles +10.1%). On Linux, 198739 confirmed no regression (1.006–1.062, 1 of 4
pairs above 5%), so there is no Linux entry.
