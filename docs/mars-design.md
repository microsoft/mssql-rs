# MARS (Multiple Active Result Sets) Design

Design specification for implementing SQL Server Multiple Active Result Sets (MARS) over `[MC-SMP]` (Session Multiplex Protocol) across `mssql-rs`.

Protocol references: [`docs/protocols/README.md`](./protocols/README.md) (`[MC-SMP]`, `[MS-TDS]`) and [`docs/protocols/spec-ambiguities.md`](./protocols/spec-ambiguities.md).

---

## 1. Goals, Scope & Non-Goals

### Goals
- Support concurrent active requests and result sets on a single physical SQL Server connection via `[MC-SMP]` 1.0 (`MC-SMP 1.7`, `MS-TDS 1.4`).
- Preserve zero breaking changes and zero hot-path overhead for non-MARS connections (`mars_enabled = false`, the default across all crates).
- Provide an **Option C public API** (callers hold a single `TdsClient` and open concurrent request handles from `&TdsClient`) backed by an **Option A internal architecture** (shared `Arc<MarsConnection>` multiplexer + per-session `TdsSessionCore` + `SmpSessionTransport`).
- Cache up to **10** idle logical SMP sessions per physical connection (`MAX_CACHED_MARS_SESSIONS = 10`, matching `Microsoft.Data.SqlClient`'s `TdsParserSessionPool`), reusing sessions across commands and closing them on disposal.
- Support standard TDS `ENVCHANGE` tokens (`MS-TDS 2.2.7.9`): Database (1), Language (2), CharacterSet (3), SqlCollation (7), standard SQL Server transactions (8, 9, 10, 11, 12, 17), and ResetConnection (18).
- Honor SQL Server's **Batch Execution Environment Copying** and **Synchronous Interleaving & Atomic DDL/DML** semantics without client-side deadlocks or stale cross-batch cache poisoning.
- Support MARS connections in **connection pooling** across `mssql-rs`, `mssql-py-core`, and `mssql-odbc`, strictly separated into distinct pools/partitions from non-MARS connections.
- Support shared explicit transactions, `RESETCONNECTION` / `RESETCONNECTIONSKIPTRAN`, idle `SessionRecovery`, `BulkCopy`, and Data-at-Execution (DAE) streamed PLP/TVP parameters over MARS.

### Non-Goals
- **Legacy servers prior to SQL Server 2005 (TDS < 7.2):** SQL Server 7.0 / 2000 (major version < 9 or negotiated TDS < 7.2) are rejected with `Error::ProtocolError` when MARS is requested.
- **Custom or out-of-spec transaction coordinator enlistments:** Only standard SQL Server transaction `ENVCHANGE` handling is supported; non-standard / custom TM enlistments remain rejected.
- **MARS enabled by default:** MARS remains opt-in (`false`) across every crate, matching `msodbcsql` and `Microsoft.Data.SqlClient`.

---

## 2. Protocol Layering & Activation

```mermaid
flowchart TB
    subgraph Consumers["Consumer Crates"]
        ODBC["mssql-odbc<br/>(per-HSTMT TdsRequest)"]
        RS["mssql-rs<br/>(&'a Client streams + deadpool)"]
        PY["mssql-py-core<br/>(PoolKey + sync/async multi-cursor)"]
        JS["mssql-js<br/>(MarsRequest + TS wrapper)"]
    end

    subgraph TdsApi["mssql-tds Public API (Option C)"]
        CLIENT["TdsClient (single logical connection)"]
        REQ["TdsRequest (concurrent owned handle)"]
        CLIENT -->|"create_request / execute_request"| REQ
    end

    subgraph Internal["mssql-tds Internal Engine (Option A)"]
        CORE["TdsSessionCore<br/>(per-session row/PLP/DAE/batch env)"]
        SHARED["Arc<MarsConnection><br/>ConnectionLifecycleState, TransactionState,<br/>SharedSettings, MarsSessionCache (cap 10)"]
        SMP_IO["SmpSessionTransport + TdsReadBuffer"]
        MUX["SmpMultiplexer + SmpDriver<br/>(single full-duplex task)"]
        STREAM["Box<dyn Stream><br/>(TCP / TLS / Schannel / NwStream / NamedPipe)"]
    end

    Consumers --> TdsApi
    CLIENT --> CORE
    REQ --> CORE
    CORE --> SHARED
    CORE --> SMP_IO
    SMP_IO --> MUX
    MUX --> STREAM
```

### Handshake & Activation Sequence (`MS-TDS 2.2.6.5`, `3.2.5.1–3.2.5.10`)
1. Connect transport (TCP, Named Pipe, Shared Memory; for TDS 8.0 Strict, perform TLS handshake first).
2. `PRELOGIN` (`0x12`) sends `MARS = 0x01` (`0x04`) when `ClientContext::mars_enabled == true`.
   - Reject with `Error::ProtocolError` if the server omits `MARS` or returns `0x00`, or reports `server_version.major < 9` (`SQL Server 2005+` required).
3. TDS 7.x TLS handshake (if `Mandatory` or `LoginOnly`) runs in plain TDS `PRELOGIN` packets (no SMP).
4. `LOGIN7` (+ `SSPI` / `FedAuthToken`) and server login response (`LOGINACK`, `ENVCHANGE`, `FEATUREEXTACK`, `SESSIONSTATE`, `DONE`) run in plain TDS (no SMP).
   - For `LoginOnly`, `disable_ssl()` strips TLS after login before SMP starts.
   - If `ENVCHANGE` Routing (20) or Enhanced Routing (21) arrives, drain the login response, close the socket, reconnect to the routed server, and repeat steps 1–4 before activating SMP.
   - Verify negotiated `LOGINACK` TDS version `>= TdsVersion::V7_2` (reject older negotiated TDS versions with `Error::ProtocolError`).
5. Immediately after final login succeeds, `NetworkTransport` transfers `Box<dyn Stream>` to `SmpMultiplexer::start(stream)`, starting the single full-duplex `SmpDriver` task. The multiplexer reads frames from the stream's next byte, so activation fails rather than lose any bytes the transport already read past the login response. Sessions are opened lazily on demand (`SYN`, starting with `SID = 0`).

---

## 3. `[MC-SMP]` Wire Framing, Flow Control & `SmpDriver`

### Wire Syntax (`MC-SMP 2.2.1–2.2.5`)
All multi-byte integers are **little-endian** (`MC-SMP 2`):

| Offset | Field | Type | Rule |
| --- | --- | --- | --- |
| 0 | `SMID` | `u8` | MUST be `0x53` (`MC-SMP 2.2.1`) |
| 1 | `FLAGS` | `u8` | Mutually exclusive single bit: `SYN=0x01`, `ACK=0x02`, `FIN=0x04`, `DATA=0x08` (`MC-SMP 2.2.1.1`) |
| 2..4 | `SID` | `u16 LE` | Unique session ID (`0..=65535`); never reused until `Closed` (`MC-SMP 3.1.4.4`) |
| 4..8 | `LENGTH` | `u32 LE` | Total bytes including 16-byte header (`== 16` for `SYN`/`ACK`/`FIN`; `>= 16` for `DATA`) |
| 8..12 | `SEQNUM` | `u32 LE` | Increments by 1 (wrapping) on `DATA` only; `0` on `SYN`; equals `seq_num_for_send` on `ACK`/`FIN` (`MC-SMP 2.2.1`, `3.1.5.1.2`) |
| 12..16 | `WNDW` | `u32 LE` | Receiver's `high_water_for_recv` (initially the session's receive window `W`) |

### Sequence Arithmetic & Flow Control (`MC-SMP 3.1.1–3.1.5.2`, `Appendix A <3>`)
- Per-SID variables initialized to: `seq_num_for_send = 0`, `high_water_for_send = 4`, `seq_num_for_recv = 0`, `high_water_for_recv = W`, `last_high_water_for_recv = W`.
- **Receive window `W` (`MC-SMP 3.1.3.1`):** when LOGINACK reports SQL Server 2017 (major 14) or later, every session starts with `W = clamp(512 KiB / packet_size, 4, 64)` packets advertised in its `SYN` (64 at the default packet size of 8000); other servers get the spec default `4` and never grow (`mars_recv_window`). With only 4 packets of credit the server stalls on every `ACK` round trip, capping MARS reads far below plain TDS. Server evidence is in [spec-ambiguities.md](protocols/spec-ambiguities.md).
- **Window growth:** each client `ACK` costs SQL Server sending time, so a session whose reader keeps up grows its window and `ACK`s less often. Retrieved packets of the current response are counted in blocks of `W`; a block retrieved at 32 MiB/s or faster grows `W` ×4, up to `clamp(8 MiB / packet_size, base, 1024)` packets, by raising `high_water_for_recv` by the growth (so it stays packets retrieved plus `W`) and advertising it at once. A request or attention (outbound `DATA`) restarts the block, so server think time never counts; a slow or paused reader never completes a fast block and stays at its base window. Growth beyond the base window is borrowed from a per-connection pool of `max - base` packets and returned once the session is past `FIN` with nothing left queued (or dropped); credit itself is never revoked, since `WNDW` must not regress, so a session holding growth is closed rather than cached when its request ends.
- **Receive memory and performance:** credit bounds what SQL Server, which sends one packet of at most `packet_size` per frame, can send ahead of a reader. A request read slowly or not at all buffers at most its base window (512 KiB), a session that grew and then paused at most its grown window (8 MiB), and a connection at most `N × 512 KiB` for `N` active requests plus the pool (7.5 MiB at the default packet size). On SQL Server 2025 a 32 MiB MARS read runs at 789 / 406 MiB/s (TLS off / on), against 513 / 291 MiB/s without growth and 847 / 538 MiB/s over plain TDS, with about half the server CPU per MiB. The trade-off is the `FIN` and `SYN` that replace a grown session, which add about 0.1 ms (0.4–0.5 ms with TLS) to the next request, so responses just over one base window (about 600 KB) run 2–10% slower than without growth.
- **Measured cost:** `mssql-tds-bench` runs one request at a time with MARS off on the client and with it on through a MARS request (`mars_workloads`, paired by `native-perf pairs`), and concurrent requests (`mars_overlap`), counting heap allocations per iteration. In one paired run against SQL Server 2025 (`17.0.5065`) at the default packet size (TLS off / on; 20 samples of 10 s; client and server on one host), a `SELECT 1` takes 5% longer / 4% less time, and a 4 MiB read runs at 535 / 354 MiB/s against 539 / 403 MiB/s over plain TDS. A 1 MiB batch takes 2.5× / 2.8× as long, because SQL Server grants each session four packets of send credit and returns two per `ACK` (`MC-SMP 3.1.3.1` in [spec-ambiguities.md](protocols/spec-ambiguities.md)). Four requests reading 1 MiB each at once reach 400 / 233 MiB/s together. A MARS request costs 8 more allocations per command (19 against 11 for `SELECT 1`, 18 against 16 KiB), while receiving into its session's arenas, as *Bounded memory & coalesced frames* below describes, costs about what plain TDS does: a 4 MiB read allocates 1,060 / 1,039 times (1.2 MiB / 337 KiB), against 1,010 times (141 KiB) over plain TDS.
- All SMP sequence/window comparisons use 32-bit modular arithmetic:
  - `seq_lt(a, b) = (a.wrapping_sub(b) as i32) < 0`
  - `seq_le(a, b) = (a.wrapping_sub(b) as i32) <= 0`
  - `seq_ge(a, b) = (a.wrapping_sub(b) as i32) >= 0`
- **Delayed ACK (`Appendix A <3>`, `MC-SMP 3.1.5.2.3`):** `high_water_for_recv` increments by 1 only when the higher-layer session reader finishes consuming a `DATA` frame from `recv_queue` (never eagerly in `SmpDriver`). An `ACK` is enqueued when `high_water_for_recv.wrapping_sub(last_high_water_for_recv) >= T`, with `T = max(2, W / 4)` at the base window (every 2 packets at `W = 4`) and `T = max(base T, W / 2)` once grown, or at once when the window grows. Because `T <= W`, retrieving everything the peer may send always advertises new credit, so flow control cannot deadlock. At most one `ACK` per session is queued at a time, and `SmpDriver` stamps it with the latest `high_water_for_recv` when it dequeues it. Outgoing `DATA` piggybacks `high_water_for_recv` and updates `last_high_water_for_recv`; redundant queued `ACK`s are elided by `SmpDriver`.
- **Zero-byte `DATA` (`LENGTH == 16`):** Validated and counted against sequence/window, then skipped by the session reader without signaling EOF to `TdsReadBuffer`.
- **Bounded memory & coalesced frames:** SQL Server emits one TDS packet per `DATA` frame (`<= 32_768 + 16`), while `[MC-SMP]` permits coalescing multiple TDS packets in one `DATA` frame. `SmpDriver` validates `LENGTH <= MAX_SMP_FRAME_LENGTH` (`256 KiB + 16`) immediately upon header decode **before allocating**, reads into one buffer in chunks of at least 64 KiB (several frames per read), copies each valid payload into its own session's receive arena so a paused session never pins other sessions' bytes, and enforces a per-SID byte budget of `W * MAX_SMP_FRAME_LENGTH`. An arena holds eight payloads of the size that starts it (at most 64 KiB). A session keeps its previous arena and copies into it again once its reader has dropped every payload cut from it, so a reader that keeps up alternates between two allocations and a paused session pins at most two arenas beyond its payloads; a payload under 1 KiB that would start an arena is copied alone, and a session enters the MARS session cache without either arena. Frames exceeding `MAX_SMP_FRAME_LENGTH` fail closed (`Error::ProtocolError`, transport aborted). Note that SMP shares one TCP byte stream, so one frame up to `MAX_SMP_FRAME_LENGTH` is the bounded head-of-line read unit.

### Single-Task Full-Duplex `SmpDriver`
- Owns `Box<dyn Stream>` exclusively (no `BiLock`), driving both `poll_read` and `poll_write`/`poll_flush` in one `poll_fn` loop with a per-poll fairness cap (`MAX_FRAMES_PER_POLL = 8`; self-wakes when more ready work remains so `current_thread` runtimes cannot starve).
- **3-state transport-safe write machine (`WriteState`):**
  - `Idle -> Writing -> Flushing -> Idle`.
  - Required by Windows `SchannelTlsStream::poll_write` (`win_tls/stream.rs:449`), which retains an encrypted partial TLS record in `pending_out` across `Poll::Pending` and would duplicate plaintext if `poll_flush` ran before `poll_write` finished. `SmpDriver` NEVER calls `poll_flush` while in `Writing`, retaining the exact `&active_write_buf[cursor..]` across `Poll::Pending`.
- **Local send quota & atomic linearization (`SendCreditGuard`):**
  - Enforces both peer window AND a local per-SID cap `MAX_LOCAL_INFLIGHT_SENDS_PER_SID = 4`: callers wait on `send_window_notify` (cancellable with 0 bytes sent) until `reserved_sends < 4 && seq_lt(seq_num_for_send.wrapping_add(reserved_sends), high_water_for_send)`.
  - Under one `SmpSessionCore` mutex acquisition, the caller verifies `!closing`, increments `reserved_sends`, and pushes `SmpWriteOp::Data` to the single FIFO driver channel. On send failure (driver gone), `reserved_sends` is decremented before releasing the lock (never dropping a lock-acquiring guard while holding the mutex).
  - Enqueueing `FIN` sets `closing = true` under the same mutex and pushes `SmpWriteOp::Fin` onto the same FIFO channel, guaranteeing `FIN` always follows committed `DATA` on the wire and blocks any later `DATA`/`ACK`.
  - `SmpDriver` stamps `SEQNUM` and `WNDW` at wire-commit time immediately before entering `WriteState::Writing`, preventing `ACK`/`DATA` sequence inversion.
- **Outbound frames built once:** the sender copies a TDS packet into its frame buffer behind a 16-byte header slot, and `SmpDriver` stamps the header in place and writes that buffer.
- **Coalesced writes (plaintext only):** frames already queued behind the first share one write and one flush, up to 64 KiB, within a per-poll budget that counts every dequeued command. SQL Server parses each TLS record as whole SMP frames totalling at most one packet plus its SMP header and resets the connection otherwise, so over TLS (`Stream::is_tls()`) every frame is written alone ([spec-ambiguities.md](protocols/spec-ambiguities.md), `MC-SMP 2.1`).
- **SID allocation:** `SmpMultiplexer::open_session` allocates SIDs in sequence from 0 (after a wrap, the next free SID) and queues each `SYN` under the same lock as the allocation. SQL Server closes the connection on a `SYN` that skips ahead of one past the highest SID opened ([spec-ambiguities.md](protocols/spec-ambiguities.md), `MC-SMP 3.3.2.2`).
- **Pipelined requests:** `NetworkTransport` waits only for the write of a request's EOM packet. Earlier packets return once committed to `SmpDriver`, still bounded by the send window and the local quota; a failed write kills the transport, which the EOM send or the next read reports.
- **Write deadlines:** a request's deadline bounds its caller's wait, not the frames it committed. `SmpDriver` writes a committed frame whole, so a caller whose deadline passes stops waiting and the frame still goes out. `DATA` and `FIN` frames carry no deadline; only an `ATTENTION` does, and the write-stall watchdog arms on the deadline of the batch being written, aborting the stream (`stream.abort()`, the connection `BrokenUnrecoverable`) when that batch is still unwritten at it. A frame queued behind other sessions' traffic past its request's deadline does not end the connection: queueing on a busy connection is not a stall. A stalled writer ends the connection through the cancellation that follows a timeout instead: an `ATTENTION` not written or not acknowledged within its bound marks its session dead, which retires the connection at once (see the backstop below), as SqlClient breaks a connection whose attention times out. A request with neither a timeout nor a cancel handle waits for a stalled writer as it would on plain TDS.
- **Send failures reach the writer:** `PacketWriter` treats only its own expiry or cancellation after a commit as having stopped waiting for a frame that still goes out. Any error the send itself reports, such as the error an aborted `SmpDriver` gives every frame it still holds, means the packet may never be written.
- **Fatal failure categories:** a failure of the physical stream reaches every session as `Error::Io` of the stream error's `io::ErrorKind`, with the original error as its source, as on a plain connection; an end of stream is `ConnectionClosed`. The stall watchdog fails every other session with `ConnectionClosed` (ODBC 08S01), and the frame whose deadline passed reports its own timeout (HYT00). A protocol violation is a `ProtocolError` naming its category once.
- **Out-of-band abort:** `SmpMultiplexer::abort()` marks the transport dead and sets an atomic abort flag that wakes `SmpDriver`, which checks it before any I/O. An abort therefore preempts a write that a wedged stream holds pending even when no deadline arms the watchdog, where a queued command would never be reached. Dropping the last `SmpMultiplexer` handle requests the same abort: `SmpDriver` sees its command channel close only between writes, so a connection dropped without closing while its write is wedged would otherwise keep the task and the stream.
- **Closing a session** (`NetworkTransport::close_transport`) drops it, which queues its `FIN` behind its committed `DATA` (`MC-SMP 3.1.4.4`) without waiting for the wire: a peer that stopped reading another session's frame cannot hold the close open. The server closes the session, and the SID is recycled, once the `FIN` goes out.
- **Receive wakeups:** each session has a single reader, which parks in `recv_data` on a per-session `AtomicWaker` and re-checks `recv_queue` after registering, so a frame dispatched in between still wakes it.
- **Driver-published liveness:** `SmpDriver` publishes liveness to an `AtomicBool` in `ConnectionLifecycleState`. `is_connection_dead()` NEVER peeks/reads the raw socket on a MARS connection (avoiding `TcpStream::is_connection_dead()` consuming a wire byte).

---

## 4. Public API (Option C) & Internal Architecture (Option A)

### Internal Split
- **`TdsSessionCore`:** Per-session `AnyTransport` (`Network(NetworkTransport)` for non-MARS, `Smp(Box<SmpSessionTransport>)` boxed for MARS to preserve `size_of::<AnyTransport>()` and `large_futures` compliance), row/PLP/DAE/attention/prepared-capture state, and batch-local environment state (`batch_database`, `batch_language`, `batch_char_set`, `batch_collation`, `batch_env_dirty`).
- **`SharedConnectionState`:** Inline in `TdsClient` for non-MARS; inside `Arc<MarsConnection>` for MARS. Holds `NegotiatedSettings` (including `login_char_set` and `env_state_uncertain`), `TransactionState`, `RecoveryContext`, `next_statement_id: AtomicU64`, `prepared_generation: AtomicU64`, `prepared_handles`, `prepared_param_encryption`, `query_metadata_cache`, `MarsSessionCache` (LIFO, max 10 clean `SmpSessionTransport`s), and `ConnectionLifecycleState`.
- **Session clients:** every checkout builds a fresh internal `TdsClient`, so no per-command state carries over. Its `NegotiatedSettings` come from a dropped session client of the same login when one is available (matched by `client_connection_id`, which each PRELOGIN regenerates) with the five environment fields re-synced, instead of a deep clone of the negotiated template per command.
- **Primary client:** the user-facing `TdsClient` checks a session out per command and returns it, with its `ActiveRequestToken`, at one completion point (`release_mars_primary_session_if_clean`). It runs where a response ends without the transport being read again (the last row set's DONE, a final no-row result, the end of the batch, `complete_failed_statement`, `close_query`), and between commands (`try_prepare_reset_connection`, `wait_for_mars_idle`, `try_revoke_if_idle`, `close_connection`, and before the primary's next admission), which covers responses ended by an error or an interruption and a command that failed before sending its request. A caller that reads a response to its end without `close_query` therefore leaves nothing active. A command that sends a request of its own first (`sp_describe_parameter_encryption`) holds its session and admission across that response's end, so the describe and the statement run under one admission; the hold belongs to the command's future, so a command dropped meanwhile ends it.
- **Always Encrypted:** the login's `ClientContext` (column encryption setting, key-store providers, CEK cache, trusted key paths) is fixed once the login completes and lives in `MarsConnection` as one `Arc`, which every client of the connection reads; `activate_mars` leaves the primary's own `RecoveryContext` empty. The clients share one `sp_describe_parameter_encryption` cache (`query_metadata_cache`, keyed by database and statement) and its round-trip count. A client uses the cache only while the connection's environment is certain and in the client's database. A describe is cached only if its request overlapped no other one (`RequestInterval`), so the server ran it in the environment the client last published, and `database_change_count` has not moved since the lookup: another request may already have changed the database on the server while its response is still unread. A describe that cannot be shared still serves its own command. The describe and the statement are two batches, so a sibling that switches the database between them makes the statement run in the other database with this one's encryption metadata; SQL Server rejects that (Msg 206, operand type clash), as it rejects any describe that no longer fits its statement. Output-parameter CEKs and cell decryptors stay with the request.

### Public `TdsClient` & `TdsRequest` Surface
- Existing `&mut self` methods on `TdsClient` remain backward-compatible and execute transparently over a cached SMP session when `mars_enabled = true`.
- New MARS methods on `TdsClient`:
  - `is_mars_enabled(&self) -> bool`
  - `create_request(&self) -> TdsResult<TdsRequest>`
  - `execute_request<'a>(&self, sql: String, options: impl Into<ExecuteOptions<'a>>) -> TdsResult<(TdsRequest, StatementResult)>`
  - `try_prepare_reset_connection(&mut self, preserve_transaction: bool) -> TdsResult<()>`
  - `wait_for_mars_idle(&mut self, timeout_sec: Option<u32>, cancel: Option<&CancelHandle>) -> TdsResult<()>`
  - `try_revoke_if_idle(&mut self) -> TdsResult<()>`
  - `begin_transaction_shared` / `commit_transaction_shared` / `rollback_transaction_shared` / `save_transaction_shared`
  - `begin_transaction_if_none(&mut self, ...) -> TdsResult<bool>`: begins a transaction unless one is active, checked once the request holds `txn_barrier`'s write lock, so sessions doing it at once begin one between them (ODBC's manual-commit begin before each statement)
  - `mars_cached_session_count(&self) -> usize` / `active_mars_request_count(&self) -> usize`
- `TdsRequest` (`Send`) exposes `ResultSet`, batch/RPC/prepared/DAE execution, `BulkCopy::new_on_request(&mut request, ...)`, cancellation, and explicit `close(self)`. Every entry point checks `checkout_generation` against the published generation, and `admit_request` re-checks it inside the lifecycle lock.
- A `TdsRequest` returns its session when a command's response ends (the end of the batch, a final no-row result, or an error that closes it) and keeps that response's output parameters, return status, INFO messages, update counts and code-page-loss flag until its next command starts, as a plain `TdsClient` does; they belong to the request, not to the session it borrowed.

### Dirty-Drop Settlement (Fail-Closed)
- **No `FIN` while a request may still run:** SQL Server puts the server session in the kill state when a MARS session is closed with `FIN` while its request is still running, or while the server holds only part of the request's message, and the connection's next request fails with Msg 596 (`docs/protocols/spec-ambiguities.md`, `MC-SMP 3.1.4.4`). Such a session is settled, or the connection retired, but never closed. The transport records the facts that decide it, so they outlive the parser state of a dropped operation:
  - part of a message is sent;
  - a response is owed whose final `DONE` has not been read (neither `DONE_MORE` nor `DONE_RPCINBATCH`, MS-TDS 2.2.7.8);
  - an `INSERT BULK` preamble's response ended and no `BulkLoad` packet followed (MS-TDS 2.2.6.1);
  - an `ATTENTION` is unacknowledged.
- **What the cache accepts:** a session goes back to `MarsSessionCache` only when nothing is owed on it: no unread or pending bytes, no partly sent message, no unsettled `ATTENTION`, and no response still owed.
  - The transport marks a response owed when a message's end-of-message is committed to `SmpDriver`. That includes a message withdrawn with `EOM | IGNORE`, which the server answers with a single `DONE_ERROR` (MS-TDS 2.2.1.7).
  - It clears the mark when the response's final packet is read. So a command whose future was dropped before its first token, which statement state cannot show, never leaves its response for the session's next user.
  - Before a new message starts on a session, the packets still framing the previous response, whose final `DONE` was read, are read first. Otherwise their end-of-message would be taken for the new response's.
- **Settlement kinds (`SmpSettlement`):** a session a request used is settled by the first kind that applies:
  - `Close`: the session or the connection already failed, or the server closed the session before its response was read whole.
  - `Ended`: the server closed the session (`FIN`, `MC-SMP 3.1.5.1.3`) after its response was read whole and nothing is left queued. Nothing of it can still run and nothing was skipped, so the session is closed, rather than cached, wherever a clean one would be released: inside a transaction too, and without the invalidation below. A framing tail still owed after the final `DONE` settles as `Tail` first.
  - `Tail`: the response's final `DONE` was read and only packets framing it remain. They are read and must carry nothing more.
  - `Discard`: the response's final packet arrived but was not all parsed. The rest is discarded locally.
  - `Withdrawal`: part of a message was sent. A header-only `EOM | IGNORE` packet of the message's type, with its next PacketID, ends it (MS-TDS 2.2.1.7, 2.2.3.1.3). Only a `DONE` with `DONE_ERROR` and without `MORE`, `ATTN` or `SRVERROR`, after nothing but `INFO` tokens, settles it: SQL Server reports a withdrawn bulk load's statement as terminated before the `DONE` (`docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.1.7`). A reset the message carried is handed back once that answer is read.
  - `Attention`: the request may still run. `ATTENTION` is sent (MS-TDS 2.2.1.7), and packets are read until a message ends in a `DONE`-family token with `ATTN` and without `MORE`.
  - `Unsettleable`: the request may still run, but an `ATTENTION` is already outstanding (a second one's acknowledgement could not be told from the first's), or the transport failed. The connection is retired.
  - Each drain reads whole packets without parsing tokens, within `DIRTY_DROP_SETTLEMENT_TIMEOUT` (5 s), and checks the deadline between packets. A settlement that fails retires the connection.
- **Interrupted operation or dropped primary command:** its parser state is gone, so a bounded cleanup task holding the request's `ActiveRequestToken` settles its session from those facts alone and caches it again.
  - Response data skipped unread (`Attention`, `Discard`, `Close`) may have changed the environment or carried session state. The environment becomes uncertain, the describe cache is cleared, and session recovery is disabled for the connection, all synchronously while the request still counts as active.
  - A transaction the batch began cannot outlive the cancellation: SQL Server scopes it to the batch and rolls it back when `ATTENTION` ends the batch (`MS-TDS 2.2.1.7` in the ledger).
- **Clean / idle / unsent drop:** Returns SMP session to `MarsSessionCache` (up to 10; excess sends `FIN`). A session holding a grown receive window is closed (`FIN`) instead, returning its growth to the pool, so every checkout starts at the base window; a `MarsSessionLease` or `TdsRequest::acquire_session_mut` that runs several commands on one session keeps its grown window until it releases the session.
- **Transaction or unsettled reset drop:** two cases synchronously transition `ConnectionLifecycleState` to `BrokenUnrecoverable`, abort `SmpDriver`, and release the active count:
  - a request dropped while it ran inside the shared transaction or changed it;
  - a request dropped after its reset went out unacknowledged, unless the reset was withdrawn.
- **Autocommit open-result drop:** Transfers the request's existing `ActiveRequestToken` and close-barrier registration atomically (never decrementing `active_requests` early) into a bounded connection-owned cleanup task spawned on the captured Tokio runtime handle (each spawn first reaps finished cleanup tasks).
  - The task withdraws a streamed write, or abandons the response with its parser state: a fully received response is drained locally, otherwise it sends `ATTENTION` and drains to `DONE_ATTN` via `AttentionSettlement`.
  - It then settles the session as above.
  - If spawning fails, the runtime is shutting down, or the cleanup is cancelled, times out, leaves a request that may still run, or observes a transaction `ENVCHANGE`, the cleanup marks the connection `BrokenUnrecoverable` and aborts `SmpDriver`.
- **Backstop:** dropping or closing a session whose request may still run retires the connection instead (`NetworkTransport`'s `Drop`).
  - A session marked dead while its request may still run (an `ATTENTION` not written or acknowledged within its bound, or a failed read or write) retires the connection at once (`NetworkTransport::set_known_dead`), not when its request releases it: it can never be settled, so its release would retire the connection anyway, and the request's holder could keep every other session waiting on a connection that may be stalled until then. This is stricter than waiting in one case: a server `FIN` arriving before the release would have let the session close without retiring the connection. Closing the primary client marks its transport dead only once the graceful close below has ended the connection.
  - The retirement takes no lock. `SmpDriver` aborts the stream and reports `Retired` when the retirement came before any other failure.
  - The connection becomes `BrokenUnrecoverable` and is never recovered. The failure hook asks whether a session retired it with the lifecycle lock held, and a session marks it retired, even after it failed, before its request releases its admission under that lock. A failure published before the retirement therefore still sees the admission or the retirement.
  - Graceful close is the one exception (below).

---

## 5. Lifecycle, Transactions, `ENVCHANGE`, Reset & Recovery

### Unified `ConnectionLifecycleState`
One short-locked state machine coordinates liveness, `active_requests` (user requests + dirty-drop cleanup tasks), `checkout_generation`, `ResetPhase`, and `SessionRecovery`:
- `Live { active_requests: u32, reset: ResetPhase, generation: u64 }`
- `BrokenIdle { generation: u64 }` — entered ONLY if physical failure occurs while `active_requests == 0 && !has_active_transaction() && reset is not InFlight && recovery_possible`. An armed reset no request has carried yet does not prevent it: the recovery login satisfies the reset.
- `Recovering { generation: u64 }` — single caller under `reconnect_mutex` rebuilds `SmpMultiplexer`, clears `MarsSessionCache` + `prepared_handles`, bumps `generation` to `g + 1`, bumps `database_change_count`, and atomically rebinds ONLY the initiating `TdsRequest` (plus default session) to `g + 1` while revoking all sibling pre-reconnect handles. A caller that waited for `reconnect_mutex` while another caller recovered, or while a reset or recycle bumped the generation, re-evaluates its admission instead of being rebound, so a revoked handle fails as revoked. The login runs the plain connection's retry policy (`reconnect_with_policy`: `connect_retry_count` attempts within the rest of the admitting command's timeout, transient errors only, cancellable) and adopts session state the same way (`RecoveryContext::adopt_reconnection`). As on a plain connection, a recovery that fails, is cancelled, or is dropped returns to `BrokenIdle { g }` for a later request to retry; only a session that cannot be recovered becomes `BrokenUnrecoverable`, and a close during the login is never undone.
- `BrokenUnrecoverable` — terminal; dropping in-flight handles never returns it to `BrokenIdle`.
- Every lifecycle lock guard republishes the generation (`0` once `BrokenUnrecoverable`) to an `AtomicU64` before unlocking, so per-call generation checks and `is_dead()` never take the lock.
- Graceful close first lets dirty-drop cleanup tasks settle for up to `DIRTY_DROP_SETTLEMENT_TIMEOUT` (5 s; each cleanup is bounded by it too), so their sessions end with a `FIN`, and aborts only the cleanups still running after that. It then waits at most `GRACEFUL_SHUTDOWN_TIMEOUT` (5 s) for `SmpDriver` to send `FIN`s and shut the stream down, then aborts the transport and returns `Error::TimeoutError`. The shutdown `FIN`s every session, including one whose request may still run. This is the one exception to the no-`FIN` rule in section 4: the lifecycle is closed for good before the `FIN`s, so no later request can find a server session in the kill state.

### `RESETCONNECTION` Protocol (`MS-TDS 2.2.3.1.2`)
- `try_prepare_reset_connection` atomically requires `active_requests == 0`, bumps `checkout_generation`, resets caches/`SessionStateTable`/defaults (including `char_set`)/`env_state_uncertain`, and sets `ResetPhase::Armed(mode)`, all under the lifecycle lock so no admission or recovery snapshot sees the new generation with the old session state. It also syncs the calling primary client's environment and transaction descriptor, which getters such as `database()` read. Infallible `prepare_reset_connection` delegates to it and fails closed (`BrokenUnrecoverable`) if active work exists.
- On `BrokenIdle` the reset applies the same revocation and invalidation without arming anything: the next request's recovery login then asks to restore only `InitSessionRecoveryData`, which is the state an acknowledged reset leaves (`MS-TDS 2.2.6.4` SESSIONRECOVERY), as a plain connection treats a reset pending across a reconnect. During `Recovering` the reset is refused as busy.
- `wait_for_mars_idle(timeout, cancel)` waits for other requests and dirty-drop cleanups to finish (waking on `idle_notify` and `reset_notify`), and refuses at once when the calling client's own command is unfinished. Pool recyclers call it before arming or revoking: ODBC `SQL_ATTR_RESET_CONNECTION` within `SQL_ATTR_CONNECTION_TIMEOUT`, then the fallible arm, whose failure marks the connection dead and is reported instead of `SQL_SUCCESS`; `mssql-rs` `reset_session` and `ping`.
- First post-reset request transitions `Armed -> InFlight` under an RAII `ResetCarrierGuard` while siblings wait on `reset_notify`, within their command timeout and cancel handle. The guard settles as soon as the carrier reads the acknowledgement token, including when the carrier is the primary client with rows still to read.
- Waiting for admission (behind a reset or a recovery), and the command's own environment re-sync, are charged to the command: a `TdsRequest` or primary-client command has only the rest of its timeout to run. `MarsHandle::acquire_session` is bounded by its own timeout and cancel handle but charges no command, because a lease runs several; its caller starts its clock first, as ODBC does with `SQL_ATTR_QUERY_TIMEOUT` (`SQL_ATTR_CONNECTION_TIMEOUT` for connection attributes). `mssql-py-core` bulk copy admits within the bulk copy's timeout, without holding the GIL.
- Conservative dispatch boundary: once the carrying packet is committed to `SmpDriver`, `reset_dispatched = true`. Pre-enqueue cancellation re-arms `Armed(mode)`; post-enqueue cancellation or missing `ResetConnection` `ENVCHANGE` (type 18) fails closed (`BrokenUnrecoverable`).

### Transactions & Standard `ENVCHANGE` (`MS-TDS 2.2.5.3.2`, `2.2.6.9`, `2.2.7.9`)
- `TransactionState { descriptor: u64, epoch: u64 }` + `txn_barrier: Arc<tokio::sync::RwLock<()>>`: every request stamps its `ALL_HEADERS` descriptor through `TdsClient::stamp_mars_transaction`, whose owned read guard lasts until the request's EOM is committed to `SmpDriver` (a parked streamed RPC keeps it in its `StreamedWriteContext`; bulk load keeps it from the `INSERT BULK` preamble through its data message); `TM_BEGIN`/`TM_COMMIT`/`TM_ROLLBACK`/`TM_SAVE` hold the exclusive write guard, taken after admission (a reset carrier the request waits for still needs to stamp its request) and within the request's timeout and cancel handle. A transaction request holds it through its whole exchange, so a request stamping behind it waits within its own timeout and cancel handle (and a bulk copy's earlier deadline), and the wait is charged, in whole seconds, to the budget its send starts with.
- A bulk copy's `UseInternalTransaction` batch claims the connection (`MarsConnection::claim_internal_transaction`): the claim fails while another request is active, and while it is held every other session's stamp and transaction request fails with a usage error instead of joining a transaction the bulk copy commits or rolls back per batch.
- `Commit`/`Rollback`/`Defect`/`TransactionEnded` clear `descriptor = 0` only when `old == current.descriptor` (CAS check). Ambiguous asynchronous `Begin` from a concurrent T-SQL batch fails closed (`BrokenUnrecoverable`).
- Supported standard `ENVCHANGE` types: Database (1), Language (2), CharacterSet (3), SqlCollation (7), Begin/Commit/Rollback/EnlistDtc/Defect/TransactionEnded (8, 9, 10, 11, 12, 17), ResetConnection (18). Custom/out-of-spec TM enlistments remain rejected.
- Batch Execution Environment Copying: SQL Server gives each MARS request a copy of the connection's environment when it starts and copies all of it back when the request ends, changed or not, with no `ENVCHANGE` for that overwrite; the request that ends last decides (`docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.7.9`). Mid-batch `Database`/`Language`/`CharacterSet`/`SqlCollation` updates stay with the batch's session until its final `DONE`, which publishes only the fields the batch changed: the rest of its copy may predate another request's change. Each request's interval, from admission to the end of its response (`ActiveRequestToken`), is stamped (`RequestInterval`). A change whose interval overlapped another request's (one running at its admission, or one admitted after it) may be undone by whichever ends last on the server, so it sets `env_state_uncertain`, bumps `database_change_count` and invalidates `query_metadata_cache`; the change read last stays published meanwhile, as msodbcsql reports it. A request whose response is abandoned unread (an interrupted request's or dropped primary command's session settled without parsing, or a dropped request's session its cleanup closes) sets it too, and disables session recovery for the connection. Only a command admitted while no other request runs re-syncs, with `SELECT DB_NAME(), @@LANGUAGE, CAST(NULL AS varchar(1))` (the cast's column metadata carries the database's default collation, the bytes `ENVCHANGE` type 7 reports), before it is sent, inside its timeout and cancel handle: while another request runs it may still copy an older environment back. Commands admitted beside others neither re-sync nor wait for one. The answer is published only if no environment change was in progress or finished while the query ran; otherwise, and after a timeout or cancellation, the state stays uncertain. Inside a transaction the state stays uncertain until a command after it, rather than re-syncing outside the transaction or retiring the connection.
- Environment accessors: `current_database()`, `current_language()`, `current_char_set()`, `get_collation()` and `database_change_count()` read the connection's published environment. `database()`, `language()` and `char_set()` return the calling client's own copy: a session client's is the environment its batch runs in, and the primary's is synced when it is admitted, when its response ends and on reset. ODBC (`SQL_ATTR_CURRENT_CATALOG`, `SQL_COLLATION_SEQ`, the `SQL_USER_NAME` cache check) and `mssql-sqlcmd` report the connection's; ODBC's per-database lookups key their answers to the copy of the session client that ran the query.
- `SESSIONSTATE` (`MS-TDS 2.2.7.21`): `SessionStateTable::update_state` enforces **unsigned monotonic** per-`state_id` ordering (`seq < existing.sequence` ignored; `u32::MAX` permanently sticky).

---

## 6. Connection Pooling & Consumer Crate Integration

MARS connections have full parity with existing in-process connection pooling, kept in **separate pools/partitions from non-MARS connections**:

- **`mssql-odbc` (`mssqlodbc`):** `MARS_Connection=Yes|No`, symmetric `SQL_COPT_SS_MARS_ENABLED` (1224; `HY011` when connected, `HY024` invalid value), `SQL_ACTIVE_STATEMENTS = 0` when MARS active; live-handle refcounted pinning (`Arc<StmtHandle>`/`Arc<DbcHandle>`) acquired before dereferencing; strict `DBC -> STMT` lock order with zero locks held during I/O; `closing` + `active_ops` + `ops_drained` disconnect barrier; `SQLEndTran`, `SQL_ATTR_RESET_CONNECTION` pooling, same-connection `secondary_lookup`, `msodbcsql` parity.
- **`mssql-rs`:** `Config::mars(bool)`, `&'a Client` lifetime-bound `MarsQueryStream<'a>` / `MarsBulkLoad<'a>` statically tied to checkout lifetime; `TdsManager::recycle` waits for dropped requests' sessions to settle (`wait_for_mars_idle`), then arms the reset (`Reset`, which also revokes idle handles) or calls `try_revoke_if_idle()` (`Ping`); separate pools per `Config`.
- **`mssql-py-core` (excluded from workspace):** `mars_enabled` included in `PreparedSqlConnection`/`PoolKey` HMAC fingerprint (strict pool partitioning) and supported in `AsyncPoolManager` / `validate_pool()`; sync `PyCoreCursor` (GIL always released before lock/I/O) and async `PyAsyncCursor` (`HashMap<CursorId, ActiveOperation>` + `JoinSet` close barrier + `_cancel_and_settle()`).
- **`mssql-js`:** `JsClientContext.mars_enabled`, NAPI `MarsRequest` (`Arc<tokio::sync::Mutex<Option<TdsRequest>>>`) via `Connection::create_request(&self)` + generation revocation on `Connection.close()`, TypeScript `SqlJsConnection.createRequest()` / `SqlJsRequest`. `Request.query` without parameters creates, runs and closes its MARS request in one native call (`Connection.queryRawOnNewRequest`): each async N-API call is a round trip between the JS thread and the Tokio runtime, and saving two took a TLS `SELECT 1` from 828 to 708 µs (median, ABBA against SQL Server 2025).

---

## 7. Slice-by-Slice Implementation Roadmap

| Slice | Scope & Deliverables | Depends On | Primary Validation |
| --- | --- | --- | --- |
| **Slice 0** | Commit `docs/mars-design.md` and `docs/mars-test-plan.md` (with Spec-to-Test Traceability Matrix). | — | Spec coverage review (`MC-SMP` + `MS-TDS`) |
| **Slice 1** | `mssql-tds`: `[MC-SMP]` wire framing (`smp/header.rs`), per-SID ADM & flow control (`smp/session.rs`), `SmpMultiplexer` / `SmpSession` (`smp/multiplexer.rs`), and 3-state full-duplex `SmpDriver` (`smp/driver.rs`). | Slice 0 | `cargo nextest run -p mssql-tds --lib smp` + TDD falsification |
| **Slice 2** | `mssql-mock-tds`: server-side `[MC-SMP]` engine (`smp.rs`), `PRELOGIN` `MARS` toggle, legacy TDS < 7.2 simulation, multi-SID concurrency, fault-injection hooks, and `ConnectionInfo` SMP telemetry. | Slice 0 | `cargo nextest run -p mssql-mock-tds` |
| **Slice 3** | `mssql-tds`: `TdsSessionCore` + `SharedConnectionState` extraction, boxed `AnyTransport::Smp`, SQL Server 2005 / TDS 7.2+ gate, post-login SMP activation (Mandatory / LoginOnly / TDS 8.0 Strict / NoEncryption / Routing), 10-session `MarsSessionCache`, Option-C `TdsClient`/`TdsRequest` API, `try_revoke_if_idle`, and fail-closed dirty-drop cleanup handoff. | Slices 1, 2 | Mock + live SQL tests, `mssql-tds-bench` non-MARS baseline |
| **Slice 4** | `mssql-tds`: standard `ENVCHANGE` support (Database 1, Language 2, CharacterSet 3 incl. reset restore, SqlCollation 7, standard SQL Server txns 8/9/10/11/12/17, ResetConnection 18; custom TM rejected), `TransactionState` + `txn_barrier`, batch-local `ENVCHANGE` + `env_state_uncertain` re-sync, Batch Execution Environment Copying, Synchronous Interleaving & Atomic DDL/DML, `docs/protocols/spec-ambiguities.md`. | Slice 3 | Unit + mock + live SQL Server integration tests |
| **Slice 5** | `mssql-tds`: `ResetPhase` + `try_prepare_reset_connection` + conservative-dispatch `ResetCarrierGuard`, unsigned monotonic `SESSIONSTATE` ordering + idle `SessionRecovery` with initiator rebinding, `BulkCopy::new_on_request`, and concurrent DAE streamed PLP/TVP parameters. | Slice 4 | Unit + mock + live SQL Server integration tests |
| **Slice 6** | `mssql-odbc` (`mssqlodbc`): `MARS_Connection=Yes\|No`, symmetric `SQL_COPT_SS_MARS_ENABLED` (`HY011`/`HY024`), `SQL_ACTIVE_STATEMENTS=0`, live-handle refcounted pinning, `DBC -> STMT` lock order, multi-`HSTMT` execution/fetch/DAE/cancel/`SQLEndTran`/`SQL_ATTR_RESET_CONNECTION`, same-connection `secondary_lookup`. | Slice 5 | `cargo nextest -p mssqlodbc`, `--profile miri-odbc`, e2e `--compare-with-msodbcsql` |
| **Slice 7** | `mssql-rs`: `Config::mars(bool)`, `&'a Client` lifetime-bound `MarsQueryStream<'a>` / `MarsBulkLoad<'a>`, deadpool `TdsManager` pooling (`Reset` & `Ping` calling `try_revoke_if_idle`, separate MARS/non-MARS pools). | Slice 5 | `cargo nextest -p mssql-rs` + `cargo bclippy` |
| **Slice 8** | `mssql-py-core` *(excluded crate)*: `mars_enabled` in `PreparedSqlConnection`/`PoolKey` + `AsyncPoolManager` MARS pooling + `pool/README.md`, multi-cursor sync (`py.detach()` GIL release) & async (`HashMap<CursorId, ActiveOperation>` + `JoinSet` close barrier). | Slice 5 | `.\scripts\bfmt.ps1`, `.\scripts\bclippy.ps1`, `cargo nextest`, `./dev/test-python.sh` |
| **Slice 9** | `mssql-js`: `JsClientContext.mars_enabled`, NAPI `MarsRequest` + `Connection.create_request(&self)` + close revocation, TypeScript `SqlJsConnection.createRequest()` / `SqlJsRequest`. | Slice 5 | `yarn build && yarn buildapi && yarn test && yarn lint && yarn format:check` |
| **Slice 10** | Hardening: `audit-test-honesty`, `variant-hunting`, finalize `docs/mars-design.md`, `docs/mars-test-plan.md` (100% matrix verified), `docs/protocols/spec-ambiguities.md`, consumer READMEs, full validation matrix. | Slices 6–9 | `.\scripts\bfmt.ps1`, `.\scripts\bclippy.ps1`, `cargo btest`, all consumer suites |

