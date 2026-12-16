# MARS (Multiple Active Result Sets) Design

Design specification for implementing SQL Server Multiple Active Result Sets (MARS) over `[MC-SMP]` (Session Multiplex Protocol) across `mssql-rs` (tracked in `#953`). Additional sections land incrementally alongside each MARS PR.

Protocol references: [`docs/protocols/README.md`](./protocols/README.md) (`[MC-SMP]`, `[MS-TDS]`) and [`docs/protocols/spec-ambiguities.md`](./protocols/spec-ambiguities.md).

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
