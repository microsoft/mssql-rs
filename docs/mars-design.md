# MARS (Multiple Active Result Sets) Design

Design specification for implementing SQL Server Multiple Active Result Sets (MARS) over `[MC-SMP]` (Session Multiplex Protocol) across `mssql-rs` (tracked in `#953`). Additional sections land incrementally alongside each MARS PR.

Protocol references: [`docs/protocols/README.md`](./protocols/README.md) (`[MC-SMP]`, `[MS-TDS]`) and [`docs/protocols/spec-ambiguities.md`](./protocols/spec-ambiguities.md).

---

## 1. Goals, Scope & Non-Goals

### Goals
- Support concurrent active requests and result sets on a single physical SQL Server connection via `[MC-SMP]` 1.0 (`MC-SMP 1.7`, `MS-TDS 1.4`).
- Preserve zero breaking changes for non-MARS connections (`mars_enabled = false`, the default across all crates) and keep their hot path free of measurable overhead.
- Provide an **Option C public API** (callers hold a single `TdsClient` and open concurrent request handles from `&TdsClient`) backed by an **Option A internal architecture** (a shared multiplexer + one internal session `TdsClient` per command running over an `[MC-SMP]` session).
- Cache up to **10** idle logical SMP sessions per physical connection (matching `Microsoft.Data.SqlClient`'s `TdsParserSessionPool`), reusing sessions across commands and closing them on disposal.
- Support standard TDS `ENVCHANGE` tokens (`MS-TDS 2.2.7.9`): Database (1), Language (2), CharacterSet (3), SqlCollation (7), standard SQL Server transactions (8, 9, 10, 11, 12, 17), and ResetConnection (18).
- Honor SQL Server's **Batch Execution Environment Copying** and **Synchronous Interleaving & Atomic DDL/DML** semantics without client-side deadlocks or stale cross-batch cache poisoning.
- Support MARS connections in **connection pooling** across `mssql-rs`, `mssql-py-core`, and `mssql-odbc`, strictly separated into distinct pools/partitions from non-MARS connections.
- Support shared explicit transactions, `RESETCONNECTION` / `RESETCONNECTIONSKIPTRAN`, idle `SessionRecovery`, `BulkCopy`, and Data-at-Execution (DAE) streamed PLP/TVP parameters over MARS.

### Non-Goals
- **Legacy servers prior to SQL Server 2005 (TDS < 7.2):** SQL Server 7.0 / 2000 (major version < 9 or negotiated TDS < 7.2) are rejected with `Error::ProtocolError` when MARS is requested.
- **Custom or out-of-spec transaction coordinator enlistments:** Only standard SQL Server transaction `ENVCHANGE` handling is supported; non-standard / custom TM enlistments remain rejected.
- **MARS enabled by default:** MARS remains opt-in (`false`) across every crate, matching `msodbcsql` and `Microsoft.Data.SqlClient`.

---

## 3. `[MC-SMP]` Wire Framing & Per-Session State Machine

### Wire Syntax (`MC-SMP 2.2.1–2.2.5`)
All multi-byte integers are **little-endian** (`MC-SMP 2`), implemented in `mssql-tds/src/connection/transport/smp/header.rs`:

| Offset | Field | Type | Rule |
| --- | --- | --- | --- |
| 0 | `SMID` | `u8` | MUST be `0x53` (`MC-SMP 2.2.1`) |
| 1 | `FLAGS` | `u8` | Mutually exclusive single bit: `SYN=0x01`, `ACK=0x02`, `FIN=0x04`, `DATA=0x08` (`MC-SMP 2.2.1.1`) |
| 2..4 | `SID` | `u16 LE` | Unique session ID (`0..=65535`); never reused until `Closed` (`MC-SMP 3.1.4.4`) |
| 4..8 | `LENGTH` | `u32 LE` | Total bytes including 16-byte header (`== 16` for `SYN`/`ACK`/`FIN`; `>= 16` for `DATA`) |
| 8..12 | `SEQNUM` | `u32 LE` | Increments by 1 (wrapping) on `DATA` only; `0` on `SYN`; equals `seq_num_for_send` on `ACK`/`FIN` (`MC-SMP 2.2.1`, `3.1.5.1.2`) |
| 12..16 | `WNDW` | `u32 LE` | Receiver's `high_water_for_recv` (initially the session's receive window `W`) |

### Sequence Arithmetic, Flow Control & Lifecycle (`MC-SMP 3.1.1–3.1.5.2`, `Appendix A <3>`)
Implemented in `mssql-tds/src/connection/transport/smp/session.rs`:

- **Session lifecycle (`MC-SMP 3.1.1.2`):** `Established`, `FinSent` (client sent `FIN`, awaiting peer `FIN` before SID recycling), `FinReceived` (server sent `FIN`, no further server packets allowed), and `Closed` (both sides exchanged `FIN` or transport shut down).
- **Per-SID variables (`MC-SMP 3.1.3.1`):** initialized to `seq_num_for_send = 0`, `high_water_for_send = 4`, `seq_num_for_recv = 0`, `high_water_for_recv = W`, `last_high_water_for_recv = W`.
- **Receive window `W` (`MC-SMP 3.1.3.1`):** `SmpSessionCore::new` takes a caller-supplied `SmpRecvWindow { base, max }`, clamping `base` to `4..=64` (`INITIAL_SMP_WINDOW..=MAX_SMP_RECV_WINDOW`) and `max` to `base..=1024` (`MAX_GROWN_SMP_RECV_WINDOW`) — keeping `max == base` when `max <= base` or constructed via `From<u32>` so fixed windows never gain growth — and advertises `base` in `SYN`. Server evidence for wider windows is in [spec-ambiguities.md](./protocols/spec-ambiguities.md).
- **Window growth:** retrieved packets of the current response are counted in blocks of `W`; a block retrieved at 32 MiB/s or faster grows `W` ×4 up to the session's clamped `max` (at most 1024), raising `high_water_for_recv` by the growth and signaling an immediate `ACK`. Outbound `DATA` restarts the block so server think time never counts. Growth beyond `base` is borrowed from a shared `SmpRecvGrowthPool` of `max - base` packets and returned once the session is past `FIN` with nothing left queued (or dropped); credit itself is never revoked, since `WNDW` must not regress (`MC-SMP 3.1.5.1`).
- **Modular 32-bit sequence comparisons (`MC-SMP 3.1.5.2`):**
  - `seq_lt(a, b) = (a.wrapping_sub(b) as i32) < 0`
  - `seq_le(a, b) = (a.wrapping_sub(b) as i32) <= 0`
  - `seq_ge(a, b) = (a.wrapping_sub(b) as i32) >= 0`
- **Delayed ACK (`Appendix A <3>`, `MC-SMP 3.1.5.2.3`):** `high_water_for_recv` increments by 1 only when `consume_recv_packet` retrieves a `DATA` payload from `recv_queue`. An `ACK` is signaled when `high_water_for_recv.wrapping_sub(last_high_water_for_recv) >= T`, with `T = max(2, base / 4)` at the base window (every 2 packets at `base = 4`) and `T = max(base T, W / 2)` once grown, or immediately on window growth. Because `T <= W`, retrieving everything the peer may send always advertises new credit, preventing flow-control deadlock. At most one `ACK` per session is queued at a time (`ack_queued`) and stamped with the latest `high_water_for_recv` by `stamp_ack_if_needed`; outgoing `DATA` piggybacks `high_water_for_recv` and updates `last_high_water_for_recv`, so `stamp_ack_if_needed` returns `None` when a queued `ACK` has become redundant.
- **Zero-byte `DATA` (`LENGTH == 16`):** accepted by `SmpHeader::decode` (`MC-SMP 2.2.5`) and validated/counted against sequence and receive-window accounting in `SmpSessionCore`, returning an empty `Bytes` payload from `consume_recv_packet`.
- **Bounded memory & receive arenas:** `SmpHeader::decode` validates `LENGTH <= MAX_SMP_FRAME_LENGTH` (`256 KiB + 16`) before payload allocation. `SmpSessionCore` enforces a per-SID byte budget of `W * MAX_SMP_FRAME_LENGTH`, copies payloads passed to `on_recv_data` into per-session receive arenas (at most 64 KiB or 8 frames of the starting payload size, reusing the previous arena once drained; payloads below 1 KiB that would start a new arena are copied standalone), and queues caller-owned `Bytes` passed to `on_recv_taken_data` without copying.
- **Local send quota (`MAX_LOCAL_INFLIGHT_SENDS_PER_SID = 4`):** `can_reserve_send` and `try_reserve_send` bound concurrently reserved outbound `DATA` frames per SID independently of the peer's advertised `WNDW`.

### Intentional Divergences from `msodbcsql` (`smux.cpp`)
Where `[MC-SMP]` permits or specifies stricter/broader handling than `msodbcsql`, `mssql-tds` follows `[MC-SMP]` and records the divergence explicitly:

- **Zero-byte `DATA` (`LENGTH == 16`):** `msodbcsql` (`smux.cpp:882-889`) rejects header-only `DATA` frames. `[MC-SMP] 2.2.5` permits `LENGTH >= 16`, so `SmpHeader::decode` accepts `LENGTH == 16` and `SmpSessionCore` validates and counts it against `seq_num_for_recv`/`high_water_for_recv` (returning an empty `Bytes` payload from `consume_recv_packet`; it counts as a packet in the current rate block but adds no bytes, so a block of only zero-byte frames never grows the window).
- **Non-`FIN` packets (`DATA` and `ACK`) in `FinSent`:** `msodbcsql` (`smux.cpp:1322-1330`) drops non-`FIN` packets once `FIN` is sent or queued. `SmpSessionCore` follows `[MC-SMP] 3.1.5.1.1` Note and `3.1.5.1.2`: in `FinSent`, inbound `DATA` payloads are ignored without buffering into `recv_queue` or advancing `high_water_for_recv`, while `DATA` and `ACK` headers are still validated and advance `seq_num_for_recv` / `high_water_for_send` so out-of-order frames or regressed `WNDW` values before the peer's `FIN` are caught as protocol errors.
- **Inbound `DATA` while `closing` (between `mark_closing()` and `stamp_fin()`):** `msodbcsql` (`smux.cpp:1322-1330`) drops non-`FIN` packets as soon as `FIN` is queued. In `SmpSessionCore`, `mark_closing()` only sets `closing = true` to block further outbound `DATA` reservations (`can_reserve_send() == false`) and suppress new ACKs and window growth (`!closing`) while already-queued outbound `DATA` ahead of `FIN` drains; `state` stays `Established` until `stamp_fin()` commits `FIN` to the wire and transitions to `FinSent`. Until `stamp_fin()` runs, inbound `DATA` continues to be validated and buffered in `recv_queue` (and any unread payloads are cleared on `FinSent -> Closed` when the peer's `FIN` arrives), keeping receive-side state transitions strictly tied to wire-committed `FIN` (`MC-SMP 3.1.1.2`).
- **Wider receive windows & half-window ACKs:** `msodbcsql` uses a fixed 4-packet window (`SMUX_BUFFER_QUEUE_SIZE = 4`) with an ACK every 2 packets; `SmpSessionCore` supports configurable base windows up to 64 and adaptive growth up to 1024 packets with half-window ACKs (empirical rationale in [spec-ambiguities.md](./protocols/spec-ambiguities.md)).

---

## 8. CI & Validation

### Correctness Coverage

| Change | Why it is needed | Where it runs |
| --- | --- | --- |
| Include `mssql-mock-tds` in explicitly selected nextest archives, test runs, and coverage reports. | The mock implements MARS and is part of the test oracle. Its tests must run even where CI selects packages rather than the whole workspace. | [Native builds](../.pipeline/templates/build-template.yml), [container builds](../.pipeline/scripts/containerized-build.sh) and [tests](../.pipeline/scripts/containerized-test.sh), and [Alpine archives](../scripts/dockerentry/alpine-build.sh). |
| Run `Microsoft.Data.SqlClient` against the mock's ordinary, typed, error, parameterized/prepared RPC (`sp_executesql`, `sp_prepexec`, `sp_prepare`/`sp_execute`/`sp_unprepare`), and MARS responses, unencrypted and over TLS. | An independent client can catch encoding mistakes that this repository's client and mock might otherwise share. This is interoperability evidence, not a SQL Server performance measurement. | [Linux x64 PR validation](../.pipeline/templates/build-template-container.yml), using a [separate script](../.pipeline/scripts/containerized-sqlclient-reference.sh) and nextest/JUnit profile. Requires .NET 10 and NuGet access; not enabled on ARM64. |
