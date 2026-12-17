# ODBC small-call optimization findings

| Candidate | End-to-end result | Disposition |
|---|---|---|
| Execute snapshot: build the descriptor snapshot directly instead of copying it through a second vector | **Inconclusive** in the preceding SQL Server 2025 experiment. The snapshot stage got faster, but the end-to-end change did not clear the identical-driver control. | Preserved the existing branch change; included it in both sides of the next experiment. |
| Native integer parameter conversion: load matching C/SQL integer types directly after the existing indicator checks | **Confirmed:** 2.40% median paired latency reduction for bind, execute, and fetch with 1,000 integer parameters. Distribution-free 96.9% median interval: **1.02%–3.12%**. | Retained. This does not establish a gain for ORM checkout or Django lookups. |

The socket-liveness probe (#947) was not repeated.

## Native integer conversion, 2026-12-16

The release baseline is `8c97b43f` plus the existing descriptor-snapshot change.
The candidate adds only native integer conversion. Both used Rust 1.99.1 and
the same C++ harness, unixODBC 2.3.14, and SQL Server 2025 Developer
17.0.5075.4. The client was pinned to CPU 18, the SQL Server process to CPUs
20–23 (separate physical cores). Traffic used encrypted loopback through the
Podman port mapping.

`ODBC_BENCH_SCENARIO=params`, `ODBC_BENCH_CALLS=500`, and
`--benchmark_filter=bind_1000_int` select the timed workload. Each leg opened a
fresh process, passed the existing preflight and warm-up, then timed 500
operations. All six leg orders ran three times in randomized order. A and A'
loaded separate byte-identical copies of the baseline; B loaded the candidate.

The unit of analysis is a block, not one of its 500 calls. The effect per block
is `100 * (1 - 2*B/(A+A'))`. The fifth and fourteenth ordered observations
bound the exact median interval under independent blocks. B beat the mean of
the two baselines in 17/18 blocks (one-sided sign test, p = 0.000072). A/A
drift, calculated as `100 * (A-A')/A`, had a median of -0.49% and interval
[-0.88%, +0.86%]. Even against the faster baseline copy in each block
(`200 * (min(A,A')-B)/(A+A')`), B was ahead in 16/18 blocks and the median
gain was 1.40%, interval [0.58%, 2.14%].

| Block | Order | A (us/op) | A' (us/op) | B (us/op) |
|---:|:---|---:|---:|---:|
| 1 | B A' A | 1713.981 | 1755.090 | 1693.043 |
| 2 | A B A' | 1789.680 | 1735.473 | 1706.597 |
| 3 | B A A' | 1716.295 | 1725.451 | 1674.843 |
| 4 | A' B A | 1741.501 | 1756.883 | 1720.693 |
| 5 | A' B A | 1725.022 | 1726.271 | 1651.204 |
| 6 | A' B A | 1722.423 | 1769.982 | 1691.643 |
| 7 | A A' B | 1716.642 | 1724.212 | 1689.186 |
| 8 | B A A' | 1716.586 | 1729.653 | 1679.257 |
| 9 | B A' A | 1715.254 | 1762.253 | 1695.570 |
| 10 | B A' A | 1724.457 | 1709.720 | 1658.009 |
| 11 | A B A' | 1801.886 | 1747.343 | 1761.486 |
| 12 | B A A' | 1705.106 | 1706.112 | 1701.960 |
| 13 | A B A' | 1707.499 | 1719.032 | 1690.336 |
| 14 | A' A B | 1772.135 | 1719.593 | 1684.364 |
| 15 | A A' B | 1708.061 | 1730.504 | 1728.144 |
| 16 | A A' B | 1726.309 | 1715.900 | 1705.901 |
| 17 | A' A B | 1709.574 | 1718.776 | 1672.820 |
| 18 | A' A B | 1743.998 | 1727.717 | 1718.223 |

Release artifact SHA-256:

- A and A': `8c220c2c52b72e886b34887dddb362c848aa43d6464e94e03cc70ba99e69f3d6`
- B: `521973b407763307dd3577bff0d0099260bdca2a7a1d719cc2ac3898a8be2552`

Validation (local logs under `target/small-call/`): repository formatting,
ODBC Clippy with all features and targets, all 2,556 ODBC library tests without
retries, and live `param_conversions_test`, `long_params_test`, and
`param_array_test` on B exited 0. Masking the high bit of the fast-path
`TINYINT` load failed the regression test (`127` instead of `255`, exit 100);
the restored code passed.

## Profiling against msodbcsql18, 2026-12-17

Same lab as above (client CPU 18, SQL Server CPUs 20–23, encrypted loopback).
Rust was profiled with frame pointers; msodbcsql18 with `--call-graph dwarf`.
Counters are `perf stat` slopes between 5,000 and 10,000 calls, which cancels
setup and preflight. Wall-time A/A'/B runs are reported only where the A/A
spread was small enough to resolve the effect.

### Where the time goes (1 INT parameter, CPU per call)

| Bucket | Rust | msodbcsql18 |
|---|---:|---:|
| `SQLExecute` (user + kernel) | 136 us (82 + 55) | 93 us (50 + 43) |
| Tokio worker thread | 35 us | 0 |
| `SQLFetch` | 11 us | ~2 us |
| Syscalls per call | 7 | 2.4 (`sendto`, `recvfrom`) |
| Context switches per call | 2 | 1 |
| User instructions per call | 48.7K | 33.0K |

Rust syscall sequence per request: 1-byte liveness `recvfrom` (EAGAIN),
`sendto`, `futex` handoff to the runtime worker, `epoll_wait`, 5-byte TLS
header `recvfrom`, body `recvfrom`, `futex` wake. msodbcsql reads ahead and
throttles its liveness probe to once per 5 ms.

Tracing was ruled out: the subscriber is installed only when
`MSSQL_TDS_TRACE=true`; tracing symbols are 0.5% of self time.

### Fixes, each implemented and measured

| # | Change | Measured effect | Status |
|---|---|---|---|
| 1 | Skip ODBC escape re-translation at execute when the SQL has no `{` | Together with #2: 1,000 INT user instructions 3.874M → 3.000M (−22.6%), wall −8.5% | Confirmed |
| 2 | Build `@Pn` names without `format!` | See #1 | Confirmed |
| 3 | Hoist `should_encrypt_parameters()` out of the per-parameter loop | 1,000 INT 3.000M → 2.923M (−2.6%); task-clock native-integer 1.52 ms → 1.11 ms (−27%) for #1–#3 | Confirmed |
| 4 | `CancelHandle::observer()` instead of `child_token()` for the client's internal read-only cancel handle | 1 INT 47.4K → 46.0K user instructions (−2.9%); below wall-time noise | Confirmed by counters only |
| 5 | `ReadAheadStream` (18 KiB) under TLS | `recvfrom` 3 → 1 per call, syscalls 7 → 5; kernel instructions median 54.3K → 50.2K, task-clock median 0.439 → 0.389 ms (6 runs each); large transfers (`narrow_2m_c15`, `wide_40k_c600`) neutral | Confirmed by counters; wall A/A'/B inconclusive (A/A spread ±5–17% on a loaded host) |
| — | PR #939 (per-connection `current_thread` runtime, draft) | Context switches 2 → 1, kernel instructions 52K → 31K (−42%), process task-clock −20%, wall −1.4% (14/18 blocks) | Confirmed; the largest remaining gap |

Read-ahead also removes the per-request probe syscall: tokio clears socket
readiness after a short read, so `try_read` no longer issues `recvfrom`.

### Measurement pitfalls

- The benchmark's `cpu_time` column is calling-thread CPU only (Google
  Benchmark default). It penalises designs that move work onto the caller
  thread, such as PR #939 (+8–9% `cpu_time` despite −20% process task-clock).
  Use `perf stat` task-clock or instruction counts for process CPU.
- Preflight runs every workload in the scenario for `clamp(calls/10, 1, 500)`
  calls; use slopes of at least 5,000 calls.

### Remaining hot spots (not yet fixed)

- Runtime worker handoff (35 us CPU, 2 `futex`, 1 extra context switch): adopt
  the PR #939 approach.
- ODBC-side `child_handle` in `new_execution_cancel`: ~16% of `SQLFetch`.
- `SQLFetch`: `HashMap<CurrentCommand>` hashing (2%), `Vec<ReturnValue>` clone
  (1.3%), trace-writer mutex with tracing off (1.3%).
- `build_named_params`: 24% of 1,000 INT CPU; `RpcParameter` is 216 bytes and
  is moved several times.
