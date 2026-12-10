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

`prepared_params/nvarchar_1000`, which has no allowance yet, would be bounded
loosely too. In 198608 and 198609 its `sp_execute` waited twice, and
`prepared_execute`'s clamped round trip, 144.5 to 148.0 µs on Linux and 114.4 to
125.8 µs on Windows, priced those waits at limits of 1.59 to 1.61 and 1.48 to
1.52 times its MARS OFF time of about 536 and 527 µs, against measured ratios of
1.198 to 1.235 and 1.116 to 1.298. About 200 µs per iteration of client cost that
allocates nothing would pass on Linux. Its section will give its derivation
run's own numbers.

The allocation ratchet is the tight guard: an extra allocation per packet, or an
extra copy into a new buffer, fails it in every pair. It does not see work that
allocates nothing, such as a copy into a reused buffer, more CPU, or a longer
wait. In this gate only the loose budget bounds that. The ODBC labs'
`write/stream_varbinary_1mb/insert_putdata` guards the same `[MC-SMP]` send path
at the 25% cap, in a separate pipeline on the same revisions; this gate does not
check its result. Full runs also record the client's own CPU per pair
(`client_cpu_percent`), reported and not gated, to measure whether a client CPU
ratchet could hold that class.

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

`mars-gate-allowances.json` lists none.
