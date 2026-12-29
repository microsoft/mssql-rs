# Tokio runtime in `mssql-odbc`

`mssql-odbc` exposes a blocking C API, but `mssql-tds` underneath it is async.
The driver bridges the two with Tokio runtimes. This document records which
runtime it uses, why, and the rules that keep it correct.

## Summary

- **Each connection (DBC) owns a `current_thread` runtime** (`ConnectionRuntime`
  in `mssql-odbc/src/handles/runtime.rs`, ADO 50014,
  [#939](https://github.com/microsoft/mssql-rs/pull/939)).
- The application thread that calls `SQLExecDirect` or `SQLFetch` drives the
  socket itself inside `block_on`, as msodbcsql does. Each wait for the server
  costs one thread wakeup instead of two.
- **Costs:** a reactor per connection (4 file descriptors per connection on
  Linux instead of 1), on-demand blocking-pool threads per connection, and a
  short-lived thread per freed connection.
- **Gives up:** progress between ODBC calls. The driver implements no async
  ODBC today. Polling-mode async fits this design; notification mode would need
  an extra thread per connection with async work in flight (see
  [Async ODBC](#async-odbc-not-implemented)).

## How a call runs

```rust
// SQLAllocHandle(SQL_HANDLE_DBC)
let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .max_io_events_per_tick(16)
    .build()?;                 // wrapped in ConnectionRuntime

// SQLExecDirect, on the application's thread
let result = dbc.runtime.block_on(client.execute(sql, params));
```

`block_on` runs the future on the calling thread. On a `current_thread`
runtime that thread also turns the I/O driver (epoll, kqueue or IOCP), so when
the server's reply arrives, the same thread is already awake to read it.

```mermaid
sequenceDiagram
    participant App as App thread
    participant W as Tokio worker
    participant S as Socket
    Note over App,S: Before: one multi_thread runtime per ENV
    App->>W: block_on parks the app thread
    S-->>W: reply ready
    W->>App: wake the app thread (2nd wakeup)
    Note over App,S: Now: one current_thread runtime per DBC
    App->>S: block_on turns the I/O driver itself
    S-->>App: reply ready, app thread continues
```

The saving is per wait, so it matters most for calls that are mostly round
trips (single-row queries, parameterized calls, ORM lookups). Measured gains are
in [#939](https://github.com/microsoft/mssql-rs/pull/939).

## Tokio facts this design relies on

| Fact | Consequence for the driver |
| --- | --- |
| `block_on` polls its future on the **calling** thread, on both flavors. | Sync ODBC never needs a worker thread: each application thread runs its own call. |
| A `current_thread` runtime has no workers. Spawned tasks run only while some thread is inside its `block_on`. | Fine for sync calls. Rules out work that must progress between ODBC calls. |
| Several threads may call `block_on` on one `current_thread` runtime. Only the thread holding the core turns the drivers; the others poll their own future and take the core when it is free. | Overlapping calls on one connection's runtime, such as a secondary-route lookup beside another call, both complete (see [Rules](#rules-for-code-on-a-connection-runtime)). |
| A socket stays registered with the runtime that created it. Polled from another runtime, it waits until its own runtime is driven, or errors once that runtime has shut down. | A connection must always be driven through its own DBC's runtime. |
| Both flavors run `spawn_blocking` on a blocking pool (up to 512 threads, each kept 10 s after going idle). Dropping a runtime waits for that work. | Freeing a connection must not drop its runtime inline (see [Lifecycle](#lifecycle)). |

## What `mssql-tds` runs on the runtime

`mssql-tds` never builds a runtime; it awaits on whichever one calls it. On the
ODBC path:

- **Queries:** one linear chain of `.await`s per call. TDS is half-duplex, so a
  connection does one thing at a time.
- **Connect:** `parallel_connect` (MultiSubnetFailover) races addresses with
  `FuturesUnordered` on the calling task. No spawned tasks.
- **Blocking steps** go to the blocking pool through `spawn_blocking`:

  | Step | Where (`mssql-tds/src/`) |
  | --- | --- |
  | DNS, on every connect to a hostname (an IP address skips it) | `connection/dns_cache.rs` |
  | Windows named-pipe open | `connection/transport/named_pipes.rs` |
  | SSPI and Kerberos handler steps | `handler/handler_factory.rs`, `handler/sspi_handler.rs` |
  | LocalDB instance start | `connection/transport/localdb.rs` |
  | Entra federated, integrated and interactive steps | `security/azure_authentication/` |

- **Spawned tasks:** only reqwest's. Every Entra token request runs its HTTP
  connection as a `tokio::spawn`ed task (hyper-util's `TokioExecutor`), which
  the requesting `block_on` drives to completion.

mssql-tds's own spawns are not on the ODBC path today:

- `diagnose_client`, which sqlcmd uses and the ODBC driver does not.
- The `[MC-SMP]` (MARS) driver task that `SmpMultiplexer::start` spawns
  (`connection/transport/smp/multiplexer.rs`), which is not wired into
  connections yet. Once MARS reaches ODBC, that task would live on the DBC's
  runtime and run only while some thread is inside its `block_on`, so nothing
  would read the socket between ODBC calls. Decide how it is driven (a thread
  per MARS connection, or a driver polled from the calling thread) before
  wiring it in.

## Lifecycle

```mermaid
flowchart TD
    A["SQLAllocHandle(DBC)<br/>build the runtime"] --> B["SQLConnect, SQLExecDirect, SQLFetch ...<br/>dbc.runtime.block_on(...)"]
    B --> C["SQLFreeHandle(DBC)"]
    C --> D{"process exiting?<br/>(RtlDllShutdownInProgress)"}
    D -- yes --> L["leak the runtime<br/>touch nothing"]
    D -- no --> E{"ENV still alive?"}
    E -- yes --> R["RuntimeReaper drops it<br/>on a thread of its own"]
    E -- no --> I["drop it inline"]
    R --> F["SQLFreeHandle(ENV)<br/>joins every reaper thread"]
```

- **Free the DBC without waiting.** Dropping a runtime waits for its
  blocking-pool work, and a login timeout can abandon a stuck `getaddrinfo` or
  Kerberos call there. `SQLFreeHandle(DBC)` therefore hands the runtime to its
  ENV's `RuntimeReaper`, which drops it on a short-lived thread. One stuck
  runtime does not hold back the others. If the thread cannot start, or the
  reaper's lock is poisoned, the free drops the runtime inline.
- **Join before unload.** `SQLFreeHandle(ENV)` joins every reaper thread.
  Returning from it lets the host unload the DLL, and a thread still running
  this module's code then is a use-after-unload (AB#47831).
- **Touch nothing at process exit.** A host can free handles from an `onexit`
  handler or static destructor during `DLL_PROCESS_DETACH`, after Windows has
  terminated every other thread. Joining then panics (AB#47509), and even
  signalling the runtime can deadlock on a lock a dead thread held (AB#47510).
  The runtime is leaked, and the OS reclaims it. Cleanup round trips on that
  path (cursor drains, `sp_unprepare`, rollbacks) are skipped for the same
  reason.

## Rules for code on a connection runtime

1. **Drive a connection only through its own DBC's runtime.** Another runtime
   cannot make its socket progress.
2. **Process-wide objects keep no runtime-bound state between uses.** A cache,
   credential or client shared across connections is used from many runtimes.
   A pooled HTTP connection, spawned task or timer would only progress while its
   creating runtime is inside `block_on`. This is why the Entra token client sets
   `pool_max_idle_per_host(0)` (`mssql-tds/src/security/azure_authentication/credential.rs`).
3. **Never hold a std lock across `block_on` if a future on the same runtime can
   block on that lock.** The thread holding the runtime's core would stop
   turning the driver, so the lock holder's I/O would never complete. The wire
   lease follows this (`mssql-odbc/src/handles/wire.rs`): an operation checks
   the client out under the DBC lock, releases the lock, then enters
   `block_on`; a second thread on the same connection sees it busy.
   Secondary-route lookups (alias types, read-only routing) enter `block_on` on
   the same runtime without the lease, and the core hand-off covers that
   overlap.
4. **Liveness checks must not trust Tokio readiness.** A `current_thread`
   runtime turns its driver only inside `block_on`, so between calls its
   readiness is stale. The idle-connection probe peeks the socket directly
   ([#825](https://github.com/microsoft/mssql-rs/pull/825)).

## Costs and limits

- **File descriptors (Linux):** an epoll fd, a `dup` of it and an eventfd per
  runtime, plus the socket: 4 per connection instead of 1. A 1024 soft limit
  allows about 250 connections.
  - Through a Driver Manager this starts at connect, since the Driver Manager
    allocates the driver's DBC only then ([parity deviations](parity-deviations.md),
    the `SQL_OV_ODBC2` entry).
  - An application that loads the driver directly pays it from
    `SQLAllocHandle(DBC)`; AB#52260 tracks building the runtime at connect
    instead.
- **Threads:** blocking-pool threads are per connection, so a burst of N
  connects to a hostname briefly holds up to N DNS threads, each kept for 10 s.
- **Allocation failure:** building the runtime can fail on descriptor or thread
  exhaustion, so `SQLAllocHandle(DBC)` can return `HY000`. msodbcsql fails there
  only on memory (`HY001`).
- **I/O events per tick:** capped at 16 (Tokio's default is 1024). Above 16
  entries, Windows `GetQueuedCompletionStatusEx` allocates kernel pool memory on
  every wait. A MultiSubnetFailover login racing more than 16 sockets gets the
  extra readiness on the next tick.

## Async ODBC (not implemented)

`SQL_ATTR_ASYNC_ENABLE` is stored, but no function returns
`SQL_STILL_EXECUTING`. ODBC has two async styles:

- **Polling:** the application re-calls the function until it stops returning
  `SQL_STILL_EXECUTING`. The driver may make progress only during those calls.
  msodbcsql works this way, and it fits this design: keep the future on the
  statement and poll it inside each call.
- **Notification** (ODBC 3.80, `SQL_ATTR_ASYNC_*_EVENT`, which msodbcsql
  implements on Windows): the driver signals an event when the work completes,
  while the application is outside the driver. That needs progress between
  calls.

On a `current_thread` runtime, a spawned task freezes as soon as `block_on`
returns:

```rust
// SQLExecDirect, async: spawn the query and return at once
let handle = dbc.runtime.spawn(async move { client.execute(sql, ()).await });
return SQL_STILL_EXECUTING;   // nothing drives `handle` from here on

// The next call can only make progress by entering block_on again
if !handle.is_finished() { return SQL_STILL_EXECUTING; }   // never true on its own
```

Supporting notification mode would need a thread per connection with async
work in flight, parked in `block_on` while the work runs. A per-ENV
`multi_thread` runtime would avoid that thread but brings back the worker hop on
every sync call.

## Alternatives considered

| Option | Why not |
| --- | --- |
| One `multi_thread` runtime per ENV (the previous design) | Every wait costs a worker-to-app-thread wakeup. Its one advantage, workers that run spawned tasks between calls, matters only for async ODBC, which is not implemented. |
| One runtime per process | Lifetime tied to library load and unload, which is awkward with `dlclose`; no isolation between environments. |
| One `current_thread` runtime per application thread (`thread_local!`) | A connection used from a second thread would be polled on the wrong runtime and stall. ODBC allows one connection to be used from several threads. |
| Per-DBC `multi_thread` | A worker pool per connection, for no sync benefit. |
| Per statement | Statements are numerous and short-lived; one runtime each is pure overhead. |
| A 1-worker sync runtime plus an N-worker async runtime | A connection cannot move between runtimes, and async is enabled per statement after connect, so the choice would have to be made too early. Tokio worker pools also cannot be resized. |
