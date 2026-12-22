# Choosing a Tokio Runtime for `mssql-odbc`

> Status: exploratory. This document reasons about *which* Tokio runtime
> configuration the ODBC driver should use and why. It is a design rationale,
> not a description of the current (experimental) wiring.

## 1. Agenda

`mssql-odbc` is a synchronous C ABI sitting on top of `mssql-tds`, which is
asynchronous to its core. Something has to bridge the two, and that something is
a Tokio runtime owned by the driver.

The question this document answers:

> **Which Tokio runtime flavor and scope should `mssql-odbc` use, given that
> ODBC is a blocking C API, `mssql-tds` is async, and applications call our
> exported functions from threads we do not control?**

To answer it we need to understand, in order (click to jump):

1. [How `mssql-tds` uses async](#2-how-mssql-tds-leverages-async) — what we are
   bridging *to*.
2. [The nature of ODBC calls](#3-the-nature-of-odbc-api-calls) — both the classic
   synchronous model and the `SQL_STILL_EXECUTING` async model (what we are
   bridging *from*).
3. [Two Tokio fundamentals](#4-two-tokio-fundamentals-everything-else-depends-on)
   that every later decision depends on.
4. [Sync ODBC: `multi_thread` vs `current_thread`](#5-sync-odbc--multi_thread-vs-current_thread) tokio runtime.
5. [Async ODBC: `multi_thread` vs `current_thread`](#6-async-odbc--multi_thread-vs-current_thread) tokio runtime.
6. [Runtime *scope*](#7-runtime-scope--where-should-the-runtime-live) — global vs
   per-ENV vs per-DBC vs per-STMT vs per-thread.
7. [A concrete recommendation](#8-conclusion--recommendation).

## TL;DR - the decision

> **Each ODBC connection (DBC) owns a `current_thread` runtime**
> (`ConnectionRuntime`, `handles/runtime.rs`; [#939](https://github.com/microsoft/mssql-rs/pull/939), ADO 50014).
>
> - The calling thread drives the socket inside `block_on`, as msodbcsql does,
>   so a round trip costs one wakeup instead of a worker hop.
> - Reactor affinity holds: a connection is pinned to its DBC's runtime, which
>   any thread can drive.
> - It gives up progress between calls without an extra thread: a
>   `current_thread` runtime runs spawned tasks only inside `block_on`. The
>   driver implements no async ODBC today (`SQL_ATTR_ASYNC_ENABLE` is only
>   stored, and no function returns `SQL_STILL_EXECUTING`); building it on this
>   design needs a driver thread per connection with async work in flight (§6).
> - Costs: a reactor per connection (extra file descriptors on Linux),
>   blocking-pool threads for blocking steps (DNS on each connect to a hostname,
>   SSPI/Kerberos, LocalDB, Entra auth steps; §2), each reused for 10 s once
>   idle, and a reaper thread per freed connection.

**Original decision, superseded by the above.** Kept for its reasoning, which
still applies if async ODBC is implemented:

> **Use a single `multi_thread` Tokio runtime per ODBC environment (ENV), with a
> small fixed `worker_threads` count (start at 1, tune to 2–4). Share it with all
> child connections and statements via `Arc<Runtime>`.**
>
> Why, in one line each:
>
> - **`multi_thread`, not `current_thread`** — it's the only flavor that can drive
>   a spawned async query *between* the app's polls (the background-progress design
>   for `SQL_STILL_EXECUTING`), and its workers turn the reactor no matter which
>   app threads are inside `block_on`.
> - **Per-ENV, one shared runtime** — a connection is pinned to the runtime that
>   created it (reactor affinity); one shared runtime means any app thread can
>   drive any connection. Per-DBC/per-STMT wastes thread pools; per-thread and
>   two-runtime splits break cross-thread connection use.
> - **Small fixed worker count** — sync `block_on` runs on the *calling* thread
>   anyway, and async ODBC is I/O-bound (msodbcsql caps it at 1 concurrent op per
>   connection), so a couple of workers suffice. Tokio pools aren't resizable, so
>   pick a value up front.
>
> The rest of this document is the *why* behind that one box.

## Key terms

> The argument leans on a handful of Tokio concepts. If any are unfamiliar, anchor
> on these before reading on:
>
> | Term | Meaning in this doc |
> | --- | --- |
> | **Runtime** | A Tokio executor instance. Owns a scheduler + an I/O **reactor**. Built via `Builder::new_multi_thread()` or `new_current_thread()`. |
> | **`block_on(fut)`** | Drives `fut` to completion on the **calling** thread, blocking it. The bridge from sync ODBC to async `mssql-tds`. |
> | **Worker thread** | A runtime-owned thread that runs `tokio::spawn`'d tasks. `multi_thread` has N; `current_thread` has 0. Both flavors also start blocking-pool threads on demand for `spawn_blocking` (up to 512, each kept 10 s after going idle). |
> | **`tokio::spawn`** | Hands a future to the runtime's scheduler (→ a worker). Returns a `JoinHandle`. |
> | **Reactor (I/O driver)** | The per-runtime epoll/kqueue/IOCP loop that watches sockets and fires **wakers** when they're ready. |
> | **Waker** | The callback a future registers so the reactor can re-poll it when its socket is ready. Re-registered on every poll. |
> | **Reactor affinity** | A socket (hence a `TdsClient`) stays registered with the reactor of the **runtime** that created it. Any thread can poll it, but it makes progress only while that runtime's driver is turned: always on `multi_thread` (its workers turn it), and on `current_thread` only while some thread is inside its `block_on`. If that runtime has shut down, I/O fails with an error. Affinity is to the *runtime*, never to a thread. |

## Reading paths

- **Just want the decision?** Read the *TL;DR* above and [§8](#8-conclusion--recommendation).
- **Want the reasoning?** Read straight through the numbered sections; each one
  is a consequence of the two facts in [§4](#4-two-tokio-fundamentals-everything-else-depends-on).

---

## 2. How `mssql-tds` leverages async

`mssql-tds` is **async-from-the-socket-up**. There is no synchronous code path
and no internal runtime — it assumes a Tokio runtime is provided by the caller.

```mermaid
flowchart TD
    A["Public API<br/>TdsClient: execute, next_row, close_query<br/>ResultSet trait"] --> B
    B["Token stream layer<br/>dyn TokenParser parse<br/>async_trait"] --> C
    C["Packet I/O layer<br/>TdsPacketReader / PacketWriter<br/>async_trait"] --> D
    D["NetworkReader / NetworkWriter<br/>async_trait"] --> E
    E["Stream<br/>AsyncRead + AsyncWrite<br/>Unpin + Send + Sync"] --> F
    F["tokio net TcpStream<br/>tokio_native_tls TlsStream<br/>named pipes"]
```

Key facts that matter for the runtime decision:

| Property | Detail |
| --- | --- |
| **Tokio-coupled** | Uses `tokio::net::TcpStream`, `tokio_native_tls`, `tokio::time::timeout`, `tokio_util::sync::CancellationToken`, and `spawn_blocking`. It needs Tokio specifically, not just any executor. |
| **Never builds a runtime** | The crate `.await`s and calls `spawn_blocking`, assuming an ambient runtime exists. The *consumer* owns the runtime. |
| **Half-duplex per connection** | TDS is request → full response → next request. One `TdsClient` does one thing at a time. No parallelism *within* a connection. (The MARS/MC-SMP driver, not yet reachable from ODBC, is a background full-duplex task; revisit the runtime choice when it is.) |
| **Concurrency scales across connections** | Multiple `TdsClient`s on separate connections can progress concurrently on the runtime. The one-at-a-time rule is per connection, not process-wide. |
| **No mssql-tds-spawned tasks on the ODBC path** | `parallel_connect` races up to 64 IPs (MultiSubnetFailover) with `FuturesUnordered` on the calling task, and SSRP awaits `recv_from` on the calling task. `spawn_blocking` runs the blocking steps: DNS (`tokio::net::lookup_host` on every connect to a hostname; an IP literal skips it), the Windows named-pipe open, SSPI/Kerberos handler steps (`handler_factory.rs`, `sspi_handler.rs`), LocalDB, and Entra's federated, integrated and interactive steps. The one spawner on the ODBC path is reqwest: every Entra token request runs its HTTP connection as a `tokio::spawn`ed task (hyper-util's `TokioExecutor`), which a `current_thread` runtime drives only inside the requesting `block_on`; that is why the shared token client does not pool connections. mssql-tds's own `tokio::spawn` is only in `diagnose_client` (sqlcmd, not ODBC), which waits at most the connect timeout and aborts the rest. The steady-state query path is a single linear chain of `.await`s. |

**Implication:** the runtime's job for `mssql-odbc` is overwhelmingly
*non-blocking I/O + cancellation + timeouts for one operation at a time per
connection*; throughput scales by having multiple active connections, not by
trying to pipeline a single connection. No path ODBC reaches today needs a
worker thread: even `parallel_connect` is concurrent on the calling task.

---

## 3. The nature of ODBC API calls

ODBC exposes two execution models. The runtime choice interacts with each
differently, so we treat them separately throughout.

### 3a. Synchronous ODBC (the default)

The Driver Manager calls an exported function and **blocks on its return
value**:

```c
SQLExecDirectW(hstmt, L"SELECT ...", SQL_NTS);   // returns only when done
```

The driver must drive the async TDS work to completion *before returning*. That
is a `block_on`:

```rust
let rc = runtime.block_on(client.execute(sql, ()));
```

The calling thread is parked inside `block_on` until the query finishes.

### 3b. Asynchronous ODBC (`SQL_STILL_EXECUTING`)

With `SQL_ATTR_ASYNC_ENABLE` set, the contract changes:

1. `SQLExecDirect` **starts** the work and returns `SQL_STILL_EXECUTING`
   immediately.
2. The application thread leaves the driver and does other work.
3. The application later re-calls the function (or `SQLFetch`); the driver
   reports `SQL_STILL_EXECUTING` until the work is done, then the real result.

From the **application's** side, the pattern is a poll loop — the same function
is called repeatedly with identical arguments until it stops returning
`SQL_STILL_EXECUTING`:

```c
// Enable async execution on the statement handle.
SQLSetStmtAttr(hstmt, SQL_ATTR_ASYNC_ENABLE,
               (SQLPOINTER)SQL_ASYNC_ENABLE_ON, 0);

SQLRETURN rc;
// First call kicks off the work; subsequent identical calls poll it.
do {
    rc = SQLExecDirectW(hstmt, L"SELECT * FROM big_table", SQL_NTS);
    if (rc == SQL_STILL_EXECUTING) {
        do_other_work();   // app thread is free; driver makes progress elsewhere
    }
} while (rc == SQL_STILL_EXECUTING);

// rc is now SQL_SUCCESS / SQL_ERROR / etc. — fetch as usual (also async-capable).
do {
    rc = SQLFetch(hstmt);
} while (rc == SQL_STILL_EXECUTING);
```

The application thread spends most of its time **outside** the driver (inside
`do_other_work()` above), re-entering only to poll. A driver can honor this two
ways:

- **Background progress** — hand the work to a *live worker* that advances it
  while the app is away, so the result is often ready by the next poll. Lowest
  latency; needs a worker thread (the design this document favors — see §6).
- **Foreground progress** — keep the in-flight future on the statement and
  advance it a little *during* each poll call, making no progress between polls.
  Needs no worker; this is msodbcsql's polling mode.

Both are spec-compliant for **polling** — they differ in latency, not
correctness: re-polling only has to *eventually* return the result. ODBC 3.80
**notification** mode (`SQL_ATTR_ASYNC_DBC_EVENT` / `SQL_ATTR_ASYNC_STMT_EVENT`,
which msodbcsql implements on Windows) is different: the driver signals the
event when the work completes, while the application is outside the driver, so
it does need progress between calls (§6). The rest of this document evaluates
the runtime through the background-progress lens, since that is the design we
favor.

### 3c. The threading reality we cannot change

> Applications create their own threads (say 4 worker threads) and call ODBC
> functions from each. **`mssql-odbc` does not own or control those threads.**

So any design that depends on "spawn our own thread per X" must do so
explicitly; we cannot assume the caller's threads behave a certain way, and we
cannot attach lifecycle to threads we did not create (except via
`thread_local!`, which attaches to *whatever* thread calls in).

---

## 4. Two Tokio fundamentals everything else depends on

Before comparing flavors, pin down two facts. Every later table is a
consequence of these.

### Fact 1 — `block_on` drives the root future on the **calling** thread

For **both** `current_thread` and `multi_thread` runtimes, `Runtime::block_on`
polls the root future on the thread that called it. The calling thread *is* the
executor for that future — it is never shipped off to a worker, and
work-stealing cannot touch it (stealing only applies to `spawn`'d tasks).

So every sequential `.await` inside the block runs on the calling thread:

```rust
// Called from thread A:
runtime.block_on(async {
    sleep(1).await;      // polled on A
    print(x);            // plain sync code — runs on A
    read_file(Y).await;  // polled on A
});
```

All three run on thread A, one after another — even on a `multi_thread`
runtime. A worker thread only gets involved if you explicitly `tokio::spawn`
inside the block; that spawned task is a *separate* future and may run on a
worker. Who turns the reactor (the I/O and timer drivers) does differ by
flavor: on `multi_thread` a worker turns it and wakes thread A, so every wait
costs a cross-thread wakeup; on `current_thread` thread A turns it itself
inside `block_on`. Either way, the block's code runs only on thread A.

Consequence: if 4 application threads each call `runtime.block_on(...)`, each
root future is driven on its own calling thread. You do **not** need 4 workers
for that — you need 4 callers, which you already have.

### Fact 2 — `tokio::spawn` only progresses while a thread is driving the runtime

`tokio::spawn` schedules a task onto the runtime's scheduler and returns a
`JoinHandle`. The question is *who polls that task*, and the two flavors differ.

**`multi_thread`** has N persistent worker threads. A spawned task is driven by
a worker immediately and independently — it progresses even while no one is
inside `block_on`.

**`current_thread`** has **zero** worker threads. The *only* driver is the
thread inside `block_on` that holds the runtime's core; other threads inside
`block_on` on the same runtime only poll their own root future until the core
is free (§5). A spawned task therefore progresses **only when both** of these
hold:

1. A thread is inside `block_on` on that runtime, **and**
2. the root future *yields* (hits an `.await` that returns `Pending`), handing
   control to the scheduler so it can interleave the spawned task.

Once `block_on` returns, the scheduler is dormant and any unfinished spawned
task is **frozen** until the next `block_on`.

```rust
// current_thread runtime
rt.block_on(async {
    let h = tokio::spawn(async {
        sleep(Duration::from_millis(100)).await;
        println!("spawned done");        // DOES print (~100ms)
        42
    });

    sleep(Duration::from_millis(200)).await; // root YIELDS here →
                                             // scheduler drives the spawn
    h.await.unwrap()                          // already finished
});
```

The spawn makes progress because the root's `sleep(200ms).await` parks the
thread *inside* `block_on`, giving the scheduler a chance to run the spawned
task. Two ways this breaks on `current_thread`:

- **Spawn-and-return:** if `block_on` returns before the spawn finishes (e.g.
  `SQLExecDirect` spawns the query and returns `SQL_STILL_EXECUTING`), the task
  freezes — nothing drives it until the app calls back in.
- **Synchronous blocking:** if the root runs `std::thread::sleep(...)` (or any
  blocking call) instead of `.await`, it never yields, so the single thread
  never services the spawn until a later yield point.

On `multi_thread`, neither case is a problem — a worker drives the spawn
regardless.

```mermaid
flowchart LR
    subgraph MT["multi_thread runtime"]
      MTcall["block_on drives the<br/>root future on the<br/>caller thread"]
      MTwork["worker pool independently<br/>drives spawned tasks<br/>(even between block_on calls)"]
    end
    subgraph CT["current_thread runtime"]
      CTcall["block_on drives the root<br/>future AND spawned tasks,<br/>but only while parked here<br/>and only when the root yields"]
      CTwork["no workers:<br/>spawns freeze once<br/>block_on returns"]
    end
```

With these two facts, the comparisons below are almost mechanical.

---

## 5. Sync ODBC — `multi_thread` vs `current_thread`

Recall the sync path is `runtime.block_on(one_operation)`. By Fact 1 the work
runs on the calling thread regardless of flavor. The differences are who turns
the reactor, what happens to `tokio::spawn`'d sub-tasks (on the ODBC path, only
reqwest's HTTP connection tasks for Entra token requests, §2), and how many
threads the process pays for.

| Aspect | `multi_thread` | `current_thread` |
| --- | --- | --- |
| Root future (the query) runs on | Calling thread (Fact 1) | Calling thread (Fact 1) |
| Reactor turned by | A worker, which then wakes the calling thread | The calling thread itself, inside `block_on` |
| `parallel_connect` IP race | Concurrent on the calling task (`FuturesUnordered`); workers do not change it | Same |
| OS threads added by driver | N workers, plus on-demand blocking-pool threads | 0 workers, plus on-demand blocking-pool threads (the blocking steps in §2) |
| Multiple app threads calling `block_on` | Each drives its own future; workers shared (mostly idle) | Supported: the first caller turns the drivers, the others hook into it and take over when it returns ([`Runtime::block_on`](https://docs.rs/tokio/latest/tokio/runtime/struct.Runtime.html#method.block_on)) |
| Footprint | Heavier (worker pool per runtime) | Minimal |
| Behavior correctness | Correct | Correct |

### Reading of the sync case

- For pure sync ODBC, the worker pool buys nothing: the only spawned tasks on
  the ODBC path are reqwest's HTTP connection tasks, which the requesting
  `block_on` drives to completion, and `parallel_connect` is concurrent on the
  calling task on either flavor.
- Sharing one `current_thread` runtime across threads is correct. Its cost is
  that one thread turns the drivers at a time, so a second thread's I/O
  progresses only while the owner is inside `block_on` or after it takes over.
  With one runtime per connection it is rare: the DBC lock serializes most
  calls on a connection, but secondary-route lookups (alias types, read-only
  routing) enter `block_on` without it, and the core hand-off covers that
  overlap.
- `multi_thread` with a small worker count "just works" for any number of
  application threads, at the cost of a cross-thread wakeup per wait.

---

## 6. Async ODBC — `multi_thread` vs `current_thread`

We favor the **background-progress** design (§3b): `SQLExecDirect` spawns the
query, returns `SQL_STILL_EXECUTING`, and a worker advances it between the app's
polls. By Fact 2, driving a spawned task between `block_on` calls needs a runtime
with its own worker — i.e. `multi_thread`. (The poll-on-caller alternative needs
no worker and works on any flavor, but forfeits between-poll progress; that is
msodbcsql's polling mode. Its notification mode needs between-call progress.)

```rust
// SQLExecDirect (async path):
let handle = runtime.spawn(async move { client.execute(sql, ()).await });
stmt.pending = Some(handle);
return SQL_STILL_EXECUTING;

// Later SQLExecDirect/SQLFetch re-entry:
if !handle.is_finished() { return SQL_STILL_EXECUTING; }
let result = runtime.block_on(handle); // completes instantly; work already done
```

Comparing the flavors **for that spawn-and-return design**:

| Aspect | `multi_thread` | `current_thread` (no helper thread) | `current_thread` + dedicated driver thread |
| --- | --- | --- | --- |
| Spawned task progresses while app thread is gone | **Yes** (worker drives it) | **No** — task frozen until someone `block_on`s | Yes (the helper thread drives it) |
| `JoinHandle::is_finished()` usable for polling | Yes | No (never finishes on its own) | Yes |
| OS threads added by driver | N workers | 0 (but the spawn model is broken) | 1 |
| Concurrent async statements across handles | Real parallelism (N>1) | N/A | Serialized on the one helper |
| Net assessment | **Works out of the box** | **Does not work** (for the spawn model) | Works, but you have hand-built `multi_thread` worker_threads(1), worse |

This table assumes one runtime per ENV, as the original decision did. With a
runtime per connection (the adopted design), a helper thread would also be per
connection, so async statements on different connections would not serialize;
the cost becomes one helper thread per connection with async work in flight.

### Reading of the async case

- For the **spawn-and-return** design, `current_thread` cannot advance the query
  between polls without bolting on a dedicated thread — and once you do that, you
  have re-implemented `multi_thread` with one worker, just with more code.
  (`current_thread` *can* run the poll-on-caller model, but that is msodbcsql's
  polling mode, with no between-poll progress.)
- `multi_thread` is the only flavor that supports the spawn-based async design
  naturally. `worker_threads(1)` is the correctness floor; bump to 2–4 if
  applications actually run multiple async statements concurrently (SQL Server is
  usually the bottleneck, so a small number suffices).
- The same conclusion extends to the event-driven async variant
  (`SQL_ATTR_ASYNC_*_EVENT`), where a worker must call `SetEvent` after the
  future completes — again impossible without a live worker.

---

## 7. Runtime scope — where should the runtime live?

Independently of flavor, *how many* runtimes and *attached to what* matters.
ODBC handles form a hierarchy: **ENV → DBC → STMT**.

| Scope | Description | Pros | Cons |
| --- | --- | --- | --- |
| **Global** (one per process) | A single `OnceLock<Runtime>` for the whole driver | Simplest; one worker pool total | Lifetime tied to library load/unload — awkward with `dlclose`; no isolation between unrelated apps in-process |
| **Per-ENV** | One runtime per `SQLAllocHandle(ENV)`, shared by child DBCs/STMTs via `Arc` | Matches ODBC ownership tree; torn down on `SQLFreeHandle(ENV)`; natural isolation per app environment | Multiple ENVs → multiple worker pools (usually fine; apps rarely allocate many ENVs) |
| **Per-DBC** | One runtime per connection | With `current_thread` (the adopted design): no workers, the caller drives its own socket, strong isolation per connection | A reactor and blocking pool per connection (extra fds on Linux); with `multi_thread` it would also be a worker pool per connection |
| **Per-STMT** | One runtime per statement | None meaningful | Absurd overhead; statements are numerous and short-lived |
| **Per-thread** (`thread_local!`) | Lazily build a `current_thread` runtime on whatever app thread calls in | No worker threads; each app thread drives its own work; no cross-thread contention | **A connection can't cross threads** (it is bound to its creating runtime's reactor, and here each thread has its own runtime — breaks even sync; see notes); breaks the spawn-based async design (Fact 2 — no worker between calls; only the poll-on-caller model would work - but there's a caveat; see notes); runtime lifetime tied to app thread exit |

### Notes

- **Per-ENV** aligns cleanly with the spec: the ENV is the app's top-level
  scope, child handles share its runtime, and freeing the ENV drops it. That
  drop has opposite requirements depending on whether the process is still
  alive. While it is,
  the runtime must be dropped normally and its threads waited for: returning
  from `SQLFreeHandle(ENV)` lets the host unload the DLL, and a runtime thread
  still executing code from this module when it does is a use-after-unload
  (AB#47831). Once a host frees handles from a `DLL_PROCESS_DETACH`/`onexit`
  path, Windows has already terminated those threads — joining them then panics
  (AB#47509) and merely signalling them still deadlocks on the scheduler locks
  they died holding (AB#47510). So `ConnectionRuntime` (`handles/runtime.rs`)
  joins while `RtlDllShutdownInProgress` reports the process is alive, and
  leaks the runtime outright once it does not. The per-DBC runtime keeps that
  guarantee by retiring each connection's runtime to its ENV, whose free joins
  them all.
- **Per-thread `current_thread`** is attractive for a *sync-only* driver because
  it adds no worker threads and each thread gets its own scheduler. **The catch is reactor affinity,
  and the key point is that the affinity is to the *runtime*, not to a thread.** A
  tokio resource — a `TcpStream`, hence the `TdsClient` that owns it — registers
  with the **reactor of the runtime that created it**, and makes progress only
  while that runtime's driver is turned. In this per-thread model each thread *has its own
  runtime*, so "the runtime that owns the connection" and "the thread that
  created the connection" collapse into one: a connection opened on thread 1
  lives on thread 1's runtime, and only thread 1's `block_on` turns its driver. If thread 2 tries
  (on *its* runtime), the poll registers a waker with thread 1's reactor — which
  is idle unless thread 1 happens to be in `block_on` — so the call hangs until
  thread 1 next enters `block_on`, or fails with an error once thread 1's runtime
  has shut down. Because ODBC explicitly lets an application use one connection handle
  from multiple threads (the driver serializes), this breaks even *sync* usage
  whenever a connection is shared across threads. **It is the exact same
  reactor-affinity hazard as the two-runtime split in §8 ("Why a fixed pool, not
  a sync-1 / async-N split") — there it arises from two role-specific runtimes,
  here from one runtime per thread; the underlying rule ("a connection is pinned
  to its creating runtime") is identical.** On top of that it cannot support the
  spawn-based (background-progress) async design and complicates lifetime. It is
  viable *only* for a sync-only driver where every connection stays on its
  creating thread — not a general answer.

  > Contrast with **per-ENV** (the original recommendation): there is a *single* runtime
  > shared by all threads, so every connection is pinned to that one runtime
  > and can be driven from any app thread — reactor affinity is satisfied for
  > free. The per-thread model loses this precisely because it has many runtimes.
- Worker count is orthogonal to scope: with per-ENV `multi_thread` you still
  choose `worker_threads(n)`. Keep `n` small (1–4); the default `num_cpus` is
  overprovisioned for ODBC's one-op-per-connection pattern.

---

## 8. Conclusion & recommendation

> Superseded by the per-DBC `current_thread` decision in the [TL;DR](#tldr---the-decision);
> this section records the original per-ENV reasoning.

### Decision drivers

1. We do not control application threads, but `block_on` already runs each
   caller's work on the caller's thread (Fact 1) — so we never need a worker per
   application thread for the **sync** path.
2. The async ODBC design we favor (`SQL_STILL_EXECUTING` with background
   progress) **requires** live workers (Fact 2). A poll-on-caller design would
   not, but it forfeits between-poll progress.
3. `mssql-tds` needs Tokio specifically (`net`, `time`, `spawn_blocking`), and
   reqwest spawns HTTP connection tasks for Entra token requests (§2).

### Recommendation

> **Use a `multi_thread` runtime, scoped per-ENV, with a small fixed
> `worker_threads` count (start at 1, allow tuning to 2–4).**

```rust
let runtime = tokio::runtime::Builder::new_multi_thread()
    .worker_threads(1)      // floor; raise if async ODBC runs many concurrent ops
    .enable_all()
    .build()?;
// owned by EnvHandle, shared with child DBC/STMT handles
```

Why this is the right default:

| Requirement | How this choice satisfies it |
| --- | --- |
| Sync ODBC from N app threads | Each `block_on` runs on its calling thread; the shared runtime adds no contention. |
| Async ODBC (`SQL_STILL_EXECUTING`) | Worker thread drives spawned tasks while the app thread is away; `JoinHandle::is_finished()` is the poll primitive. |
| `parallel_connect` | Concurrent IP race on the calling task; the worker does not change it. |
| Thread footprint | One small worker pool per ENV, regardless of how many app threads call in. |
| Lifetime | Tied to ENV; dropped on `SQLFreeHandle(ENV)`, waiting for the runtime's threads while the process is alive and skipping teardown entirely once it is exiting. |

### Why a fixed pool, not a sync-1 / async-N split

A natural idea is to run sync ODBC on a 1-worker pool and grow the pool when
async ODBC (which can use real concurrency) kicks in. We considered this and
rejected it:

- **Tokio pools are not resizable.** `worker_threads(n)` is fixed at `Builder`
  time and immutable for the runtime's life — there is no API to grow or shrink
  a runtime's worker pool. So "start at 1, bump to 4 on first async use" is not
  possible on a single runtime.
- **A two-runtime split (sync-1 + lazily-built async-N) is fiddly.** Tokio
  resources (sockets, timers) are bound to the reactor that registered them. The
  `tokio::net::TcpStream` that `mssql-tds` opens inside `TdsClient` registers its
  fd with the reactor of whichever runtime was active during `create_client`, so
  that `TdsClient` makes progress only while that runtime's driver is turned — a
  second runtime cannot take it over. A connection created on the sync runtime
  therefore can't cheaply migrate to the async runtime mid-life, which forces a
  per-connection runtime decision at connect time. But ODBC enables async
  *per statement, later* (§3b), so at connect time we don't yet
  know which runtime a connection will need. Two runtimes also double the
  reactor/timer-wheel overhead.
- **Extra workers are nearly free, and often unnecessary.** Sync `block_on` runs
  on the *calling* thread (Fact 1), so idle workers don't affect the sync path.
  And async ODBC is I/O-bound — matching msodbcsql's
  `SQL_MAX_ASYNC_CONCURRENT_STATEMENTS = 1`, a single connection never has more
  than one in-flight async op, and even many concurrent async *connections*
  mostly sit parked on socket reads. One worker multiplexes them comfortably.

**Decision:** provision a **single fixed `multi_thread` pool per ENV** with a
small `worker_threads` count (start at 1; raise to 2–4 only if profiling shows
workers CPU-saturated). A couple of parked idle workers is cheap insurance for
the async path and avoids the reactor-affinity complexity of multiple runtimes.

### When to reconsider

- **Sync-only build, extreme thread-frugality:** a per-thread `current_thread`
  runtime (`thread_local!`) adds no worker threads. Only choose this if async ODBC is
  explicitly out of scope and the per-thread lifetime is acceptable.
- **Heavy concurrent async workloads:** raise `worker_threads` after profiling;
  do not jump to `num_cpus` reflexively.
- **Never** use per-STMT runtimes, or per-DBC `multi_thread` ones — the
  worker-pool-per-handle cost is not justified. (Per-DBC `current_thread`, with
  no workers, is the adopted design; see the TL;DR.)

### One-line summary

`current_thread` cannot support the spawn-based (background-progress) async
design; `multi_thread` (per-ENV, tiny worker count) covers both sync and async.
That was the original recommendation. The sync-only driver now uses a per-DBC
`current_thread` runtime (see the TL;DR).
