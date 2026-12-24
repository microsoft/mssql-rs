# Small-call latency: where mssql-odbc's CPU goes vs msodbcsql

A CPU profile of one small prepared statement, run on both drivers on Windows.
It explains why mssql-odbc is slower than Microsoft ODBC Driver 18
(msodbcsql) on small single-round-trip calls, even though bulk fetch is
1.2-9.8x faster. Work item:
[ADO 50014](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50014).

## Summary

- **The time goes to CPU, not to the network.** Both drivers send one 83-byte
  packet and receive one 86-byte packet per call, with one thread wakeup in
  each direction. mssql-odbc uses more CPU per call: **1.7x** in the profiled
  run, and **2.3-3.0x** calling-thread CPU in the lab.
- **Removing the Tokio worker-thread hop helped, but not much.** Draft PR
  [#939](https://github.com/microsoft/mssql-rs/pull/939) runs each connection on
  its own single-threaded runtime. It saves about 10-12 us/call in the lab,
  which leaves a 20-41 us/call gap.
- **No single hotspot.** 453 driver functions show up in the profile, and the
  largest takes about 3 us/call. Most of the extra CPU comes from two sources:
  - the async I/O design on Windows (Tokio/mio code, and the kernel work that
    mio's polling method causes)
  - general code weight in the ODBC and TDS layers (allocations, copies, drops,
    tracing spans, timestamps)
- **Fixing one thing at a time moves only a few microseconds.** Closing most of
  the gap probably needs a lighter request/response path, not a list of
  micro-fixes. This is an inference; see [Possible next steps](#possible-next-steps).
- **Update, 2026-12-21:** on current `main`, the Windows lab gap is about half
  what it was a week earlier. mssql-odbc still uses 1.6-2.1x msodbcsql's
  calling-thread CPU per small call (see [The lab gap](#the-lab-gap)). The
  CPU profile below was taken before the perf PRs that merged in between, and
  it has not been re-taken.

## Background

### The lab gap

Perf pipelines 2325 (Linux) and 2326 (Windows), ADO runs 196347 / 196348.
SQL Server runs on the same VM, with TLS and PacketSize 16192. mssql-odbc here
is the PR #939 build (per-connection `current_thread` runtime). msodbcsql is
18.6.2.1.

| Benchmark (us/call) | OS | mssql-odbc | msodbcsql | Gap |
|---|---|---:|---:|---:|
| `latency/prepared_select_param` | Linux | 144.4 | 117.5 | +26.9 |
| `latency/prepared_select_param` | Windows | 129.1 | 88.1 | +41.0 |
| `latency/exec_direct_select1` | Linux | 205.5 | 185.4 | +20.1 |
| `latency/exec_direct_select1` | Windows | 196.9 | 164.4 | +32.5 |

`latency/prepared_select_param` exists only on the measurement branch
(`984fdba7`). It is not in `main`'s harness. The closest benchmark on `main` is
`param/bind_1_int_4b/execute_fetchone`, which runs `SELECT CAST(? AS INT)` and
reads the value with `SQLGetData`.

The gap is still there on current `main`, which does not include #939.
The table compares two nightly runs on `main`, a week apart:

- 2026-12-13/14: runs 199452 (Linux) and 199537 (Windows), `main` @ `ec41b721`
- 2026-12-21: runs 202357 (Linux) and 202332 (Windows), `main` @ `12b3c240`

| Benchmark (us/call) | OS | `main` 12-14 | `main` 12-21 | msodbcsql 12-14 | msodbcsql 12-21 | Gap 12-14 | Gap 12-21 |
|---|---|---:|---:|---:|---:|---:|---:|
| `latency/exec_direct_select1` | Linux | 211.1 | 214.1 | 187.5 | 183.0 | +23.6 | +31.1 |
| `latency/exec_direct_select1` | Windows | 210.6 | 191.1 | 164.7 | 169.9 | +45.9 | +21.2 |
| `param/bind_1_int_4b/execute_fetchone` | Linux | 158.3 | 149.1 | 120.1 | 135.9 | +38.2 | +13.2 |
| `param/bind_1_int_4b/execute_fetchone` | Windows | 161.7 | 128.7 | 94.2 | 91.1 | +67.5 | +37.6 |

- **Windows:** `main` got 19.5 us/call faster on `exec_direct_select1` and
  33.0 us/call faster on `bind_1_int_4b`. msodbcsql moved by 5.2 us/call at
  most, so the gap roughly halved.
- **Linux:** the week-to-week comparison is not reliable. msodbcsql's
  `bind_1_int_4b` moved by 15.8 us/call although that driver did not change,
  so these lab VMs vary by at least that much between runs.
- In the 2026-12-13/14 runs, msodbcsql was within 2.4 us/call of its values in
  runs 196347/196348.
- Several small-call perf PRs merged between the two dates (see
  [Possible next steps](#possible-next-steps)). Which ones caused the Windows
  improvement was not bisected.

`main` still uses more calling-thread CPU than msodbcsql in the 2026-12-21
runs:

| `cpu_time` (us/call), 2026-12-21 | OS | `main` | msodbcsql | Ratio |
|---|---|---:|---:|---:|
| `latency/exec_direct_select1` | Linux | 39.0 | 23.7 | 1.6x |
| `latency/exec_direct_select1` | Windows | 46.9 | 25.0 | 1.9x |
| `param/bind_1_int_4b/execute_fetchone` | Linux | 45.2 | 26.8 | 1.7x |
| `param/bind_1_int_4b/execute_fetchone` | Windows | 71.9 | 34.4 | 2.1x |

### The hypothesis that was tested

By default, the driver uses one Tokio `multi_thread` runtime per ENV handle,
with one worker thread (`mssql-odbc/src/handles/env.rs`). When a response
arrives, the kernel wakes the Tokio worker, and the worker then wakes the
application thread. That is two wakeups for each round trip. msodbcsql waits on
the socket from the calling thread (`TcpWSA::ReadSync`). On Windows that is an
overlapped `WSARecv` plus `WaitForSingleObject`; on Linux it is `poll()` plus
`recv()`.

PR #939 gives each connection its own `current_thread` runtime, so the
application thread drives the I/O itself and the extra hop is gone.

| Saved by #939 (us/call) | `exec_direct_select1` | `prepared_select_param` |
|---|---:|---:|
| Linux | -12.3 | -12.0 |
| Windows | -10.4 | -10.3 |

The hop was real, but it was not the main cost. Google Benchmark's `cpu_time`
counts CPU on the calling thread only. Even after #939, mssql-odbc's
`cpu_time` per call is well above msodbcsql's:

| `prepared_select_param` `cpu_time` (us/call) | mssql-odbc | msodbcsql | Ratio |
|---|---:|---:|---:|
| Linux | 54.5 | 23.7 | 2.3x |
| Windows | 84.4 | 28.1 | 3.0x |

On Windows, `cpu_time` comes from `GetThreadTimes`, which advances in
15.625 ms steps. Over 5,000 calls, that is about 3.1 us/call per step, so the
Windows values are coarse.

So the remaining gap is CPU spent on the application thread, not time spent
waiting. The profile below shows where that CPU goes.

## Terms used

| Term | Meaning |
|---|---|
| Tokio runtime | The async executor that drives mssql-tds. `multi_thread` runs tasks on worker threads. `current_thread` runs them on the thread that calls `block_on`. |
| mio | Tokio's low-level I/O layer. It asks the OS which sockets are ready. |
| IOCP | I/O completion port: the Windows queue that reports finished I/O. mio waits on it with `GetQueuedCompletionStatusEx`. |
| AFD | The Windows kernel driver behind Winsock sockets. mio uses an "AFD poll" request to learn when a socket becomes readable, and has to re-arm it after each event. |
| Kernel pool | The kernel heap. Each AFD poll request and IOCP completion allocates from it. |
| Liveness probe | `is_connection_dead`: a socket peek before every request to detect a dropped connection. |
| Inclusive time | CPU spent in a function plus everything it calls. |
| Sampled CPU | The profiler records the running thread's stack about 8,000 times a second. Time per function is estimated from sample counts. |

## How each driver waits for a response

```mermaid
flowchart TB
    subgraph MS["msodbcsql: calling thread waits on the socket"]
        direction LR
        M1["SQLExecute"] --> M2["WSASend"] --> M3["Overlapped WSARecv +<br/>WaitForSingleObject"] --> M4["Kernel wakes<br/>app thread"] --> M5["Parse response"]
    end
    subgraph RS["mssql-odbc with PR 939: app thread runs Tokio"]
        direction LR
        R1["SQLExecute"] --> R0["Liveness probe<br/>(socket peek)"] --> R2["send"] --> R3["Tokio park:<br/>mio GetQueuedCompletionStatusEx"] --> R4["Kernel wakes<br/>app thread"] --> R5["Re-arm AFD poll,<br/>recv"] --> R6["Poll async state<br/>machines, parse"]
    end
    subgraph DEF["mssql-odbc default: per-ENV multi_thread runtime"]
        direction LR
        D1["App thread<br/>block_on"] --> D2["Kernel wakes<br/>Tokio worker"] --> D3["Worker wakes<br/>app thread"]
    end
```

PR #939 removes the extra wake in the bottom path. The other differences stay:
the IOCP + AFD poll mechanism, the probe, and the async state machines.

## Results

### Same for both drivers (measured)

- On the wire, each call is exactly 1 TCP send of 83 bytes and 1 TCP receive
  of 86 bytes.
- Each call has about 1 thread wakeup in each direction. This also confirms
  that #939 removed the worker hop.

### CPU per call by component

Sampled CPU in the traced run, us/call. These figures describe this capture
only. Tracing and the local machine inflated the two drivers by different
amounts, so the absolute values, the 1.71x ratio and the shares below do not
carry over to the lab directly (see [Profiling overhead](#profiling-overhead)).
Use them to see where mssql-odbc spends extra CPU, not exactly how much.

| Bucket | mssql-odbc | msodbcsql | Delta |
|---|---:|---:|---:|
| Driver user code, total | 74.1 | 21.7 | +52.4 |
| &nbsp;&nbsp;mssql-tds (protocol + async functions) | 27.0 | | |
| &nbsp;&nbsp;std/core: alloc, drop, tracing, stack checks | 19.1 | | |
| &nbsp;&nbsp;Tokio/mio user code | 14.7 | | |
| &nbsp;&nbsp;ODBC layer | 13.3 | | |
| User heap alloc/free + `memcpy`/`memset` | 18.8 | 1.1 | +17.6 |
| Kernel thread wake/wait | 33.3 | 18.5 | +14.9 |
| Kernel pool alloc/free (mostly IOCP + AFD poll requests from mio) | 14.1 | 1.7 | +12.3 |
| Kernel other (syscall entry, IRP, MDL, handles) | 58.4 | 50.3 | +8.1 |
| Kernel network stack (TCP, AFD, filter drivers) | 58.6 | 52.4 | +6.2 |
| Kernel IOCP/AFD poll specific | 3.6 | 0.6 | +3.0 |
| TLS crypto, ntdll misc, Driver Manager + harness | 21.2 | 18.9 | +2.4 |
| **Total** | **282** | **165** | **+117 (1.71x)** |

### Where the +117 us gap goes

Shares of the gap in this capture.

| Cause | Buckets above | Delta | Share |
|---|---|---:|---:|
| Our driver code (ODBC + TDS + std) | Driver user code minus Tokio/mio | +37.7 | ~32% |
| Tokio/mio user code | Tokio/mio user code | +14.7 | ~13% |
| Heap allocation and copies (many small allocations, large async futures being moved) | User heap + `memcpy` | +17.6 | ~15% |
| mio's Windows I/O method, in the kernel | Kernel pool + IOCP/AFD poll | +15.3 | ~13% |
| Kernel wake/wait, network stack, syscall work | Wake/wait + network + other | +29.2 | ~25% |
| TLS, ntdll, Driver Manager | Last row | +2.4 | ~2% |

The profile shows heap and copy cost, but not which design choice caused it.
That cost comes partly from async state machines being moved, and partly from
ordinary allocations in the ODBC/TDS code. So the two big causes overlap:

- **Async architecture on Windows:** ~26% (Tokio/mio code + mio kernel work),
  up to ~41% if all the heap/copy cost belongs to it.
- **General code weight:** ~32%, up to ~47% if all the heap/copy cost belongs
  to it.
- **Kernel wake, network, and syscall differences:** ~25%. Some of this may be
  loopback or VM timing rather than driver behavior (see [Caveats](#caveats)).

### By ODBC call (inclusive, local us/call)

| Call | mssql-odbc | msodbcsql | Ratio |
|---|---:|---:|---:|
| `SQLExecute` | 225 | 135 | 1.7x |
| `SQLFetch` | 15.5 | 4.0 | 3.9x |
| `SQLCloseCursor` | 4.3 | 1.2 | 3.6x |

Inside `SQLExecute`:

| Step | mssql-odbc | msodbcsql | Notes |
|---|---:|---:|---|
| Send | 126 (`ws2_32!send`) | 99 (`WSASend`) | Same AFD buffered-send path. The extra cost is loopback receive-completion and thread-wake work that runs inside the send: IRP completion 40 vs 16. |
| Wait for and read the response | 35.5 (Tokio park) + 16.9 (`recv`) | 36 (`TcpWSA::ReadSync`) | Tokio park is mio's `GetQueuedCompletionStatusEx` plus the AFD poll re-arm. |
| Liveness probe | 7.2 | 0.5 | mssql-odbc probes before every request. msodbcsql probes at most once per 5 ms. |

### No single hotspot

453 distinct driver functions have samples. The largest is
`mio::poll::Poll::poll` at about 3 us/call. Other visible ones:

| Function | us/call |
|---|---:|
| `core::ops::drop::Drop::drop` | 1.3 |
| `__security_check_cookie` | 1.1 |
| `read_utf16_long` | 1.1 |
| `std::time::Instant::now` | 0.7 |
| `tracing::span::Span::log` | 0.7 |

## What this means

Measured:

1. The latency is not lost to the network or to extra round trips. Wire
   traffic and wakeup counts are the same. mssql-odbc uses more CPU per
   small call: 1.7x msodbcsql in the profiled run, and 2.3-3.0x
   calling-thread CPU in the lab.
2. Removing the Tokio worker hop (#939) saves about 10-12 us/call in the lab.
   It also moves some I/O-driver work (mio polling) onto the application
   thread.

Inferred from the breakdown (shares are for this capture):

3. Roughly a third of the gap comes from the async design on Windows, and
   roughly a third to a half comes from general code weight in the ODBC and TDS
   layers. The overlap between the two is the heap/copy cost. The rest is
   kernel wake and network-stack differences.
4. The cost is spread thinly over hundreds of functions, so each targeted fix
   moves only a few microseconds.

## Possible next steps

These are recommendations, not commitments. Savings are local profile numbers
unless noted.

- **Rate-limit the liveness probe.** About 7 us/call locally. *Done in
  [#947](https://github.com/microsoft/mssql-rs/pull/947):* the probe is skipped
  for 1 s after the last server response, while msodbcsql's window is 5 ms
  ([parity-deviations.md](parity-deviations.md) item 55).
  [#825](https://github.com/microsoft/mssql-rs/pull/825) also changed the probe
  to a non-consuming socket peek. Per #947, the lab confirmed no speedup.
- **Remove tracing spans and `Instant::now`** from the per-call hot path where
  possible.
- **Reduce allocations and copies on the execute path.** This includes
  `SQLExecute` staging: the parameter snapshot, running SQL text translation
  again, and building the parameters. *Partly done:*
  - [#1097](https://github.com/microsoft/mssql-rs/pull/1097) converts matching
    integer parameters directly.
  - [#1099](https://github.com/microsoft/mssql-rs/pull/1099) skips escape
    translation when the SQL has no `{`, and builds `@Pn` names without
    `format!`.
- **Prototype a synchronous request/response fast path:** blocking send and
  receive on the application thread, without mio. This measures how much of
  the async-architecture share can be recovered. A sans-IO protocol core is
  the larger version of this idea. Related changes have merged since the
  profile; none of them were measured separately here:
  - [#945](https://github.com/microsoft/mssql-rs/pull/945),
    [#1073](https://github.com/microsoft/mssql-rs/pull/1073) and
    [#1102](https://github.com/microsoft/mssql-rs/pull/1102) handle some
    buffered reads without entering the runtime.
  - [#1094](https://github.com/microsoft/mssql-rs/pull/1094) buffers TLS
    transport reads, to cut receive syscalls.
- **Profile on a lab VM, on current `main`.** The local machine compresses the
  gap between the drivers even without tracing (see
  [Profiling overhead](#profiling-overhead)). Only a lab profile can show
  whether the shares hold there, and which buckets the PRs above reduced.

## How it was measured

| Item | Value |
|---|---|
| OS / server | Windows, local SQL Server 2022 (16.0.1220.3) over loopback |
| Connection | TLS (`Encrypt=Mandatory`, `TrustServerCertificate`), PacketSize 16192 |
| Driver under test | Branch `dev/theekshna/perf-measure-50014-runtime` @ `cdf1d278` (same driver code as #939), release build with line-table debug info |
| Reference | msodbcsql 18.7.1 (the lab uses 18.6.2.1) |
| Harness | [`mssql-odbc-bench`](../../mssql-odbc-bench/README.md), scenario `latency` |
| Benchmark | `latency/prepared_select_param`: `SQLPrepare("SELECT ?")` once with one bound `SQL_C_SLONG`. Each call sets a new value, then runs `SQLExecute`, `SQLFetch`, `SQLCloseCursor`. Measurement-only (see [The lab gap](#the-lab-gap)). |
| Calls per trace | About 16.5k (preflight plus 3 x 5,000 timed) |
| Profiler | xperf kernel trace: CPU sampling at about 8 kHz with stacks, plus TCP/IP network events |
| Analysis | Symbolized; grouped by module and function, and by caller/callee (butterfly) views. ETW sampling overhead excluded from totals. |

### Profiling overhead

The table compares three runs of `prepared_select_param`:

- **Lab:** Windows run 196348.
- **Untraced local:** same machine as the profile, run on 2026-12-14 with no
  tracing. The mssql-odbc build is #939 merged onto `main` @ `19af7c47`. Values
  are the median of 8 rounds, with the driver order alternated each round, and
  5 x 5,000 calls per round. No other build was running during any round.
- **Traced local:** the profiled run. Values are the mean of 3 x 5,000 calls.

| Metric (us/call) | Driver | Lab | Untraced local | Traced local |
|---|---|---:|---:|---:|
| Wall time | mssql-odbc | 129.1 | 221.6 | 443.9 |
| Wall time | msodbcsql | 88.1 | 172.2 | 399.6 |
| Calling-thread CPU (`cpu_time`, mean) | mssql-odbc | 84.4 | 147.7 | 259.4 |
| Calling-thread CPU (`cpu_time`, mean) | msodbcsql | 28.1 | 80.0 | 166.7 |
| `cpu_time` ratio | | 3.0x | 1.85x | 1.56x |
| Wall-time ratio | | 1.47x | 1.29x | 1.11x |

The lab `cpu_time` values are medians.

Measured:

- Most of the shrinkage happens without tracing. The `cpu_time` ratio falls
  from 3.0x in the lab to 1.85x on the local machine. Tracing then lowers it
  to 1.56x.
- The local machine is slower than the lab even without tracing: wall time
  1.7x higher for mssql-odbc and 2.0x for msodbcsql. Tracing roughly doubles
  it again.
- The untraced local run also repeats the #939 result. Merging #939 onto
  `main` saves 20.4 us/call on `exec_direct_select1` and 22.2 us/call on
  `prepared_select_param`, and the saving was positive in all 8 rounds of
  each. The lab saving was 10-12 us/call, so the share of wall time saved is
  similar (about 7-9% locally, 5-8% in the lab).
- On 2026-12-21, the #939 comparison was repeated on the same machine:
  `main` @ `12b3c240` vs the same commit with #939 @ `68b923a4` merged in.
  Paired within each round, #939 saved a median 24.0 us/call on
  `exec_direct_select1` and 14.8 us/call on `prepared_select_param`. The saving
  was positive in 11 of 12 pairs. The drivers' absolute timings from that day
  are not used: the machine was much noisier, and msodbcsql's round medians
  for `exec_direct_select1` ranged from 187 to 323 us/call.
- The sampled totals in the component table (282 / 165) measure something
  different from the calling-thread `cpu_time` (259.4 / 166.7), so the two do
  not match exactly.

Not established:

- Why the local machine compresses the ratio. Possible causes are the VM,
  extra network filter drivers, and the newer msodbcsql (18.7.1 locally,
  18.6.2.1 in the lab). Per-call costs that are the same for both drivers
  would shrink the ratio. This is an inference.
- The untraced and traced runs used different mssql-odbc builds (#939 on
  2026-12-14 `main` vs `cdf1d278`) and ran on different days.
- No lab profile exists, so nothing shows that the shares in this capture
  match the lab.

## Caveats

- The CPU profile is a snapshot of `cdf1d278` (early December 2026). It was
  taken before the PRs listed in [Possible next steps](#possible-next-steps)
  merged. On current `main`, the liveness-probe, receive-path and parameter
  staging costs are probably lower, but this was not re-profiled.
- Windows only. Linux and the original `multi_thread` runtime were not
  profiled.
- The local reference was msodbcsql 18.7.1; the lab uses 18.6.2.1.
- The component ratios and shares come from one traced capture. The local
  machine and tracing both shrink the gap between the drivers (see
  [Profiling overhead](#profiling-overhead)). No lab profile exists to show
  that the shares hold there.
- The +15 us kernel wake/wait difference occurs with equal wakeup counts. Part
  of it may be loopback or VM timing, not driver behavior.
- The lab numbers come from a single pipeline run per OS (5 repetitions plus
  confirmation rounds).
