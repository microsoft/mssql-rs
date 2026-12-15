# Spec Ambiguities Ledger

Section-keyed log of places where `[MS-TDS]` or `[MC-SMP]` is unclear, underspecified, or
contradicts what SQL Server or a reference driver (`msodbcsql`, `Microsoft.Data.SqlClient`,
`mssql-jdbc`) actually does on the wire.

The spec prose is not the final authority — real SQL Server behavior is. When the spec leaves a wire
detail open or disagrees with SQL Server, verify the behavior empirically and record the resolution
here so future contributors do not re-derive it.

Complements the protocol references in [`README.md`](./README.md):

- Official `[MS-TDS]` / `[MC-SMP]` specifications (and optional local Markdown copies under
  gitignored `docs/protocols/.local/`).
- This file — verified spec-vs-server gotchas and resolutions.

**Workflow:** managed by [`spec-ambiguity-ledger`](../../.github/skills/spec-ambiguity-ledger/SKILL.md).
Consult this ledger by section number before implementing a protocol section. When you resolve a
genuine ambiguity, add an entry in the same commit as the fix and its test.

**What does not belong here:** wire layouts that are unusual but clearly specified in the spec.
Document those inline with [`spec-cited-comments`](../../.github/skills/spec-cited-comments/SKILL.md)
and pin them with a unit test rather than adding ledger noise.

## Index

| Doc | Section | Topic | One-line resolution |
| --- | --- | --- | --- |
| `MS-TDS` | `2.2.1.7` | The answer to a withdrawn message | SQL Server answers a withdrawn SQL batch with a single `DONE_ERROR` but a withdrawn bulk load's data with `INFO` 3621 first, so a withdrawal settles on a `DONE_ERROR` after nothing but `INFO` tokens, and any other answer retires the connection |
| `MC-SMP` | `2.1` | SMP frames over TLS records and named-pipe messages | SQL Server parses each TLS record, and each message on its message-type named pipes, as whole SMP frames totalling at most one packet plus its SMP header, and drops the connection otherwise, so over TLS and named pipes each frame is written alone |
| `MC-SMP` | `3.1.3.1` / `3.1.5.2.3` | Receive window wider than the initial four packets | SQL Server 2017–2025 honor a client `WNDW` of up to 1024 packets, and each client ACK costs the server sending time; MARS starts at ~512 KiB of credit, grows to ~8 MiB and ACKs every half window while a reader keeps up, keeps a grown session's window for the next request through the session cache, and keeps 4 packets / ACK every 2 for other peers |
| `MC-SMP` | `3.3.2.2` | SID of a new session | SQL Server closes the connection on a `SYN` whose SID skips past one above the highest SID opened (closed lower SIDs may be reused), so SIDs are allocated in sequence and each `SYN` is queued under the allocation lock |

## MS-TDS 2.2.1.7 — The answer to a withdrawn message

**What the spec says / leaves open.** `[MS-TDS] 2.2.1.7` has a client end a partly sent message with
a packet carrying `IGNORE` and `EOM`, and the server then "returns a table response with a single
DONE token ... that has a status of DONE_ERROR". It does not single out a bulk load's data message
(`BulkLoad`, `0x07`), which the server starts loading before the message is complete.

**What really happens.** On SQL Server 2025, with TLS off and on:
- A SQL batch withdrawn while it is still being sent is answered by a single `DONE` with
  `DONE_ERROR`, as the spec says.
- A bulk load's data withdrawn after 20,000 rows were sent is answered by an `INFO` token first
  (Msg 3621, class 0, "The statement has been terminated."), then by a `DONE` with `DONE_ERROR`
  and without `MORE`, `ATTN` or `SRVERROR`. No row of it is loaded.

**Resolution (what we do).** A settlement without parser state takes as the answer to a withdrawal
a `DONE` with `DONE_ERROR` and without `MORE`, `ATTN` or `SRVERROR`, preceded by nothing but `INFO`
tokens, at most 8 KiB in all. Any other answer retires the connection, an `ERROR`, `ENVCHANGE` or
`SESSIONSTATE` token among it included: nothing then shows the withdrawal left the session as it
was.

**Authoritative source.** Live SQL Server 2025 (`mcr.microsoft.com/mssql/server:2025-latest`):
a 16 MiB batch dropped while being sent and a bulk copy dropped while its source stalled after
20,000 rows, whose answer was captured in a driver trace.

**Pinned by.** Follow-up `#953` MARS transport PRs (`mssql-tds/src/connection/transport/network_transport.rs`
withdrawal-drain unit tests and `mssql-tds/tests/test_mars_live.rs`).

## MC-SMP 2.1 — SMP frames over TLS records and named-pipe messages

**What the spec says / leaves open.** `[MC-SMP] 2.1` layers SMP "above existing reliable transport
mechanisms", TCP and named pipes among them (SQL Server supports both, footnote `<1>`), and defines
it as transport-independent, so a peer should parse frames out of a byte stream. With `[MS-TDS]`
encryption the stream under SMP is TLS, and neither spec says how SMP frames may fall across TLS
records or named-pipe messages.

**What really happens.** SQL Server parses each TLS record on its own. A record must hold whole SMP
frames, at most the negotiated packet size plus the 16-byte SMP header in total. Otherwise SQL Server
resets the connection (`WSAECONNRESET`):
- A frame split across records fails, even when it is written alone.
- A record holding more than one packet of whole frames fails. At packet size 8,000, records of whole
  frames up to 8,016 bytes work and 8,032 bytes fail; at 4,096, 4,112 work and 4,128 fail.

Small records holding several frames work, for example seven `SYN`s and a `DATA` frame (238 bytes),
or a `SYN` and seven `DATA` frames (898 bytes). Over plaintext TCP any number of frames per write
works. A frame longer than 16,384 bytes cannot fit in one record. Resets once blamed on any record
holding more than one frame were out-of-order `SYN`s (`MC-SMP 3.3.2.2`).

SQL Server's named pipes are message-type: each client write is one message, which it reads on its
own under the same limit, without TLS too. At packet size 8,000, messages of whole frames up to
8,016 bytes work and 8,032 bytes fail: SQL Server closes the pipe, and the client's next read fails
with `ERROR_PIPE_NOT_CONNECTED` (233). Small messages holding several frames work, for example a
`SYN` and a 136-byte `DATA` frame (168 bytes), or two `FIN`s (32 bytes).

**Resolution (what we do).** The SMP driver coalesces queued frames into one write only when the
underlying stream does not delimit writes (plain TCP). Over TLS and over named pipes every frame,
including graceful-shutdown `FIN`s, is written alone, including a pipe left in the TDS 7.4 handshake
wrapper after login-only TLS. MARS over TLS also caps the requested packet size so each frame fits
one TLS record.

**Authoritative source.** Empirical, `mcr.microsoft.com/mssql/server:2025-latest` with the Windows
Schannel engine: 15 concurrent MARS requests, each sending 40 KB batches, with frames coalesced up to
a byte limit or records capped below a frame, at packet sizes 4,096 and 8,000; tcpdump captures of
the client's record sizes. Named pipes: SQL Server 2025 LocalDB (17.0.4025.3) over its
`\\.\pipe\LOCALDB#…\tsql\query` pipe, unencrypted throughout since LocalDB does not support encryption:
live MARS requests with coalesced writes capped at 8,016, 8,032 and 8,040 bytes and uncapped.

**Pinned by.** Follow-up `#953` SMP driver and transport PRs (`mssql-tds/src/connection/transport/smp/driver.rs`,
`network_transport.rs`, `named_pipes.rs`, and `message/login.rs`).

## MC-SMP 3.1.3.1 / 3.1.5.2.3 — Receive window wider than the initial four packets

**What the spec says / leaves open.** `[MC-SMP] 3.1.3.1` initializes `HighWaterForRecv` to 4, and
`3.1.5.2.2` advances it by one per packet the higher layer retrieves, so the receive window stays
at four packets. The `4.1` SYN example calls `WNDW = 4` "the default of 4 receive buffers posted",
`3.1.5.2.1` notes a maximum send window of 4 "for the implementation described in this document",
and `3.1.5.2.3` leaves the ACK algorithm to the implementation (Appendix A `<3>`: Microsoft ACKs
every other retrieved packet). The spec does not say whether a peer honors a larger window.

**What really happens.** With four packets of credit and an ACK every two, a session receives two to
four packets per round trip: a 4 MiB MARS result ran at 57 MiB/s against 747 MiB/s over plain TDS
on the same connection path. Advertising a larger initial `WNDW` (and therefore a larger
`HighWaterForRecv` thereafter) works on SQL Server 2017 (`14.x`), 2019, 2022 and 2025 (Linux
containers): the server streams up to the advertised credit with no error, up to a 1024-packet
`SYN` window, and accepts a `WNDW` that jumps by hundreds of packets in one ACK, on every one of
these versions. SQL Server itself still advertises four packets and ACKs every two, so
client-to-server throughput is unchanged: a 1 MiB batch through a MARS request takes 2.5× as long
as over plain TDS on SQL Server 2025, and 2.8× with TLS.
A message of P packets waits ⌈(P − 4) / 2⌉ round trips for credit: 64 for a 1 MiB batch at the
default packet size of 8,000, and 31 at 16,368 (SQL Server 2025 `17.0.5065.9`). The cost follows
the round trips, not the bytes. Over loopback with TLS in one VM, each round trip took about
255–260 µs at either packet size. There the batch took 4.2× as long as over plain TDS at 8,000 and
3.0× at 16,368, and an 8-packet parameter list 1.5×. Microsoft ODBC Driver 18 (`18.7.2.1`) waits
the same: with MARS on, it took as long as this driver for every such message (the 1 MiB batch
19.9 ms against 20.6; a 1 MiB `varbinary(max)` parameter at 16,368 bytes 14.8 ms against 15.9).

Beyond about 64 packets, credit stops being the limit; **ACK frequency** is. With 64 packets of
credit and an ACK every 16, the server still holds 31–60 credits after each burst of DATA, but its
bursts start about 150 µs after each client ACK, and each ACK costs it about 140 µs of sending time.
A 16 MiB read (SQL Server 2025, MiB/s with TLS off / on) runs at 373 / 252 with 64 packets and an
ACK every 16, at 454 / 257 with 1024 packets and an ACK every 16, at 604 / 389 with 1024 and an ACK
every 256, and at 667 / 382 with 512 and an ACK every 256, against about 700 / 485 over plain TDS.
Too little headroom stalls again: 64 packets with an ACK every 48 runs at 264 / 218.

**Resolution (what we do).** When LOGINACK reports SQL Server major version 14 or later, MARS
sessions start with `512 KiB / packet_size` packets of credit (clamped to 4..=64) and a delayed ACK
every quarter window (at least every 2 packets). A session whose reader retrieves a whole window of
the current response at 32 MiB/s or faster grows its window ×4, up to `8 MiB / packet_size` packets
(at most 1024), advertises the growth at once, and then ACKs every half window. Growth comes from a
per-connection pool, so the sessions of one connection together hold at most one grown window
beyond their base windows. A grown session keeps its growth in the MARS session cache, where it
has no request and SQL Server sends nothing on it; the next large read reuses it at the grown
window instead of opening a new session that ramps up from the base window again. The cache keeps
one grown session, and growth returns to the pool when its session closes. One queued ACK per
session is stamped with the latest window. Every other peer, including Azure SQL Database's fixed
`12.0` version, keeps the spec default of 4 packets and an ACK every 2, and never grows.

**Authoritative source.** Empirical measurement against `mcr.microsoft.com/mssql/server`
`2017-latest`, `2019-latest`, `2022-latest`, and `2025-latest`. The send window was measured on
SQL Server 2025 `17.0.5065.9` (Linux container, 16 CPUs), with a Linux client on the same VM over
loopback with TLS, comparing `mssql-tds` against Microsoft ODBC Driver 18 `18.7.2.1` at packet
sizes 8,000 and 16,368.

**Pinned by.** `mssql-tds/src/connection/transport/smp/session.rs` +
`wide_window_admits_full_credit_and_acks_every_quarter`,
`retrieving_everything_sent_always_leaves_peer_credit`,
`one_queued_ack_per_session_carries_the_latest_window`,
`fast_reader_grows_its_window_and_acks_less_often`, `growth_needs_32_mib_per_second_of_payload`,
`growth_is_advertised_at_once_even_off_the_ack_schedule`,
`growth_pool_is_conserved_across_sessions` (plus driver, session-cache, mock, and live tests in
follow-up `#953` PRs).

## MC-SMP 3.3.2.2 — SID of a new session

**What the spec says / leaves open.** `[MC-SMP] 3.3.2.2` tells the client to "choose a unique
session identifier (SID)" for each new session, and `2.2.1` only requires the SID to be unique
among the sessions of the connection. `3.1.4.4` lets a SID be reused once both sides have sent
`FIN`. Nothing constrains which unused SID a client picks, or the order of `SYN`s.

**What really happens.** SQL Server accepts a `SYN` only for the SID one above the highest SID opened
so far on the connection (SID 0 first) or for a closed SID below it. It closes the connection on a
`SYN` that skips ahead, without logging anything (a TCP reset when client data is still unread). A
first `SYN` for SID 1, 5, 100 or 65,530, a `SYN` for SID 2 after only SID 0, and `SYN`s for SIDs 13,
14 and 15 sent before 12 all close the connection. Reusing closed lower SIDs works, and so does
wrapping from SID 65,535 back to 0.
`Microsoft.Data.SqlClient` increments `_nextSessionId` and sends the `SYN` under one lock, so its
`SYN`s never skip ahead.

**Resolution (what we do).** SID allocation hands out SIDs in sequence from 0 and, after they wrap,
the next free SID. Opening a session allocates the SID and queues its `SYN` under the same lock, so
`SYN`s reach the wire in SID order. Queuing the `SYN` after releasing that lock let concurrent opens
overtake each other (for example `SYN` 1 ahead of `SYN` 0), and SQL Server closed up to one
connection in three that opened four sessions at once, with or without TLS.

**Authoritative source.** Empirical, `mcr.microsoft.com/mssql/server:2025-latest`, plaintext and
TLS: tcpdump captures of the resets; SID allocation forced to start at 5, 65,530 or 100 counting
down, to step by 2, and to reuse the lowest free SID; 99,000 sessions on one connection across the
wrap. Reference driver: `dotnet/SqlClient`
`src/Microsoft.Data.SqlClient/src/Microsoft/Data/SqlClient/ManagedSni/SniMarsConnection.netcore.cs`
(`CreateMarsSession`) and `SniMarsHandle.netcore.cs` (its constructor sends `SMUX_SYN`).

**Pinned by.** Follow-up `#953` SMP driver and mock PRs (`mssql-tds/src/connection/transport/smp/driver.rs`
and `mssql-mock-tds/src/smp.rs`).

## Entry template

```markdown
## MS-TDS X.Y.Z — <topic>

**What the spec says / leaves open.** <what the prose states and fails to pin down>

**What really happens.** <observed SQL Server and/or reference-driver behavior>

**Resolution (what we do).** <concrete rule implemented in mssql-rs>

**Authoritative source.** <live SQL Server test/capture and/or reference-driver file:line>

**Pinned by.** `<crate/src/...>` + `<test name(s)>`
```

Keep entries sorted by document (`MS-TDS`, then `MC-SMP`) and then numerically by section number.
Mirror each entry's one-line resolution into the index table above.
