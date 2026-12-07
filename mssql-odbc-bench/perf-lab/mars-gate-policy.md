# MARS ON/OFF gate allowances

The same-candidate gate in the perf lab compares MARS ON with MARS OFF on one
driver build (see [Same-candidate MARS](../README.md#same-candidate-mars-and-the-pr-smoke-invocation)).
A workload fails when ON takes more than 5% longer than OFF in at least 3 of 4
adjacent pairs.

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

## Rules

- **Eligible cost.** Only time spent inside SQL Server, or waiting on SQL
  Server's protocol limits, and only as measured. Cost in the driver is never
  eligible: it is fixed instead.
- **SQL Server share.** For each of the 4 pairs:
  (mean ON SQL Server CPU − mean OFF SQL Server CPU) ÷ mean OFF wall time. The
  harness records SQL Server's CPU for every sample in two counters.
  `server_cpu_seconds` counts what the workers of its schedulers used, to the
  millisecond: statement execution, where SQL Server's per-request MARS cost
  shows. `server_process_cpu_seconds` counts every thread of its process, user
  and kernel time, which includes the socket I/O the schedulers do not count,
  where `[MC-SMP]` framing and flow control cost SQL Server most; it advances in
  clock ticks (15.6 ms on Windows), so it describes only samples of half a second
  or more. An allowance uses `server_cpu_seconds` unless its entry names
  `server_process_cpu_seconds` as its `share_counter`, which its section
  explains. Both count all of SQL Server, which on the perf hosts runs only the
  benchmark. Means, not medians, because SQL Server reports that CPU in whole
  milliseconds and averaging the samples averages out the rounding. Where SQL
  Server waits rather than computes (a protocol limit), the workload's section
  explains how the share was measured instead.
- **Allowance.** `allowed_percent` = 5 + the largest share among the 4 pairs of
  the derivation run, rounded up to a whole percent, and at most 25%. A share
  below 2 points gets no allowance.
- **Evidence.** Each measured allowance cites its derivation run (lab log or
  pipeline build) and the commit it measured. The workload's section below
  explains the mechanism.
- **Microsoft ODBC.** Microsoft ODBC Driver 18's MARS ON/OFF ratio on the same
  workload is recorded as context only. It is never the basis.
- **Hosts.** Allowances are per host OS (`windows`, `linux`), each from that
  host's own runs. A value carried over from another host until measured is
  marked `provisional` and reported as such.

## When to re-derive

- The perf host's SQL Server version changes.
- A workload changes: catalog id, data, operation count or packet size.
- The driver's MARS I/O model, receive window or ACK policy changes.
- The report warns that a measured share is more than 2 points above an
  allowance's basis.

A re-derivation can only lower an allowance or remove it unless a section
explains the new cost. An allowance whose share falls below 2 points is
removed.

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

`share_counter` is optional; without it the share is from `server_cpu_seconds`.

The comparator rejects:

- a workload the run's catalog does not pair;
- an `allowed_percent` that is not 5 plus the share, rounded up, or 25 when
  that is more;
- a share below 2 points;
- a `share_counter` other than the two counters above;
- a `policy_section` with no heading in this file;
- a measured entry with no `evidence`;
- a host other than `windows`, `linux` or `macos`.

## Allowances

### SQL Server statement CPU

`write/insert_2000_c3/executemany`,
`write/insert_1000_rows_c3_33kb/prepare_bind_execute` and
`write/insert_1000_rows_c10_128kb/prepare_bind_execute`.

SQL Server spends more CPU executing each of these inserts when the request
arrives on a MARS session. In the lab, statement CPU per `executemany`
execution (`sys.dm_exec_query_stats.total_worker_time`) rose 12–13% with MARS
for this driver under either of its I/O models, and 14% for Microsoft ODBC
Driver 18. The extra time is in SQL Server's query modules (`sqllang`,
`sqlmin`), not in its kernel time, and thread wake-ups between the two
processes barely change (ETW). A sample takes 13–22 ms, too short for
`server_process_cpu_seconds`, so the share is from `server_cpu_seconds`.

| Workload | ON/OFF median | Pair shares | Allowed | Microsoft ODBC ON/OFF |
|---|---:|---|---:|---:|
| `executemany` | +6.0% | 10.9, 8.9, 6.4, 4.6 | 16% | +6.4%, 3 of 4 pairs over 5% |
| `prepare_bind_execute`, 33 KB | +4.8% | 0.0, 0.0, 4.7, 4.6 | 10% | +6.7%, 3 of 4 |
| `prepare_bind_execute`, 128 KB | +3.7% | 3.8, −1.2, 3.8, 9.0 | 14% | +5.4%, 2 of 4 |

Windows: NE perf lab gate emulation P9 on 2026-12-07, commit `1f804a84`,
SQL Server 2025 on the benchmark's VM over loopback, 4 pairs of 5 samples.
Linux uses these values, provisional, until a Linux derivation run.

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

| Driver | ON/OFF median | Pair shares | Allowed |
|---|---:|---|---:|
| This driver | +11.6% | 20.4, 13.0, 15.4, 10.7 | 25% (cap) |
| Microsoft ODBC, context | +9.3%, 4 of 4 pairs over 5% | 12.4, 15.2, 19.4, 12.3 | — |

With MARS on, the two drivers take the same time: 820 and 815 ms a sample in
lab run P8. `write/stream_nvarchar_1mb/insert_putdata`, whose client-side
conversion overlaps the waits, takes 5.7% less time with MARS and needs no
allowance. Evidence and Linux as in the section above.
