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
| `MS-TDS` | `2.2.3.1.2` | `RESETCONNECTION` with cached idle MARS `[MC-SMP]` sessions | Pre-existing idle cached SMP sessions survive `RESETCONNECTION` carried on another SID and remain usable for concurrent requests without needing `FIN` |
| `MS-TDS` | `2.2.5.3.2` / `2.2.6.9` | MARS `ALL_HEADERS` `OutstandingRequestCount` & error 3981 on `TM_COMMIT` | Send `OutstandingRequestCount = 1`; `TM_COMMIT` while another MARS session has a pending multi-packet result fails with error 3981 and terminates the server transaction (`@@TRANCOUNT = 0`) with a transaction-end `ENVCHANGE` |
| `MS-TDS` | `2.2.5.4.3` / `2.2.7.4` | `INTNTYPE` columns without `fNullable` | Set `fNullable` on `INTNTYPE` columns; `Microsoft.Data.SqlClient` reads a non-nullable `INTNTYPE` column as fixed-length and misreads its length byte as data |
| `MS-TDS` | `2.2.6.4` | LOGIN7 `PacketSize` with MARS over TLS | An encrypted SQL Server grants 16,384 to larger requests and then resets a MARS connection on its first 16,400-byte SMP frame, so MARS over TLS requests at most 16,368 |
| `MS-TDS` | `2.2.7.9` | `ENVCHANGE` type 17 (`TransactionEnded`) payload layout | `NEWVALUE` is 0 bytes and `OLDVALUE` is the 8-byte LE ended transaction descriptor (matching the section table, not the contradictory prose note) |
| `MS-TDS` | `2.2.7.9` | Environment `ENVCHANGE`s under MARS | Every MARS request copies its whole environment back to the connection when it ends, changed or not, with no `ENVCHANGE` for that overwrite; a batch publishes only the fields it changed, a change whose request overlapped another's leaves the environment uncertain, and only a request admitted alone asks the server; the shared describe cache keeps only answers from a request that overlapped no other |
| `MC-SMP` | `2.1` | SMP frames over a TLS-encrypted connection | SQL Server parses each TLS record as whole SMP frames totalling at most one packet plus its SMP header and resets the connection otherwise, so over TLS each frame is written alone |
| `MC-SMP` | `3.1.3.1` / `3.1.5.2.3` | Receive window wider than the initial four packets | SQL Server 2017–2025 honor a client `WNDW` of up to 1024 packets, and each client ACK costs the server sending time; MARS starts at ~512 KiB of credit, grows to ~8 MiB and ACKs every half window while a reader keeps up, and keeps 4 packets / ACK every 2 for other peers |
| `MC-SMP` | `3.3.2.2` | SID of a new session | SQL Server closes the connection on a `SYN` whose SID skips past one above the highest SID opened (closed lower SIDs may be reused), so SIDs are allocated in sequence and each `SYN` is queued under the allocation lock |

## MS-TDS 2.2.3.1.2 — `RESETCONNECTION` with cached idle MARS `[MC-SMP]` sessions

**What the spec says / leaves open.** `[MS-TDS] 2.2.3.1.2` specifies that `RESETCONNECTION`
resets session state on the physical connection before executing the carrying request, but does not
state whether other idle logical `[MC-SMP]` sessions already open in a client's MARS session cache
are torn down (`FIN`) by SQL Server or remain valid across the reset.

**What really happens.** On live SQL Server 2025 (`17.0.4025.3`, LocalDB), after caching `>= 2`
idle SMP sessions and sending a `RESETCONNECTION`-flagged batch on one SID, SQL Server restores
login defaults (e.g. `tempdb` back to `master`) and keeps the remaining cached idle SMP sessions
open and immediately usable for concurrent post-reset queries.

**Resolution (what we do).** Keep idle clean `[MC-SMP]` sessions in `MarsSessionCache` across
`RESETCONNECTION` (while clearing session-bound prepared handles, recovery delta state, and
restoring login defaults in `SharedEnvState`), verifying quiescence (`active_requests == 0`) before
arming the reset.

**Authoritative source.** Empirical measurement on live SQL Server 2025 (`17.0.4025.3`).

**Pinned by.** `mssql-tds/tests/test_mars_live.rs` +
`live_mars_batch_env_copying_temp_table_error_3997_and_reset_cached_sessions`.

## MS-TDS 2.2.5.3.2 / 2.2.6.9 — MARS `ALL_HEADERS` `OutstandingRequestCount` & error 3981

**What the spec says / leaves open.** `[MS-TDS] 2.2.5.3.2` describes `OutstandingRequestCount` in
the `ALL_HEADERS` transaction-descriptor header as `1` for non-MARS and the number of outstanding
requests for MARS, without stating whether modern SQL Server requires a dynamic count or whether
rejecting `TM_COMMIT` with error 3981 leaves the transaction active or ends it.

**What really happens.** On live SQL Server 2025 (`17.0.4025.3`), sending
`OutstandingRequestCount = 1` on every MARS batch/RPC (as `msodbcsql` does) works for concurrent
requests inside explicit transactions. `Microsoft.Data.SqlClient` instead sends its count of open
results, so a second concurrent autocommit reader carries `2`. Issuing `TM_COMMIT`
while a sibling MARS session still has a pending multi-packet result fails with SQL Server error
3981 (`class 16`), ends the transaction server-side (`@@TRANCOUNT = 0`), and emits a
transaction-end `ENVCHANGE`.

**Resolution (what we do).** Send `OutstandingRequestCount = 1` with the active connection-scoped
`TransactionDescriptor` (synchronized under `txn_barrier`) and rely on server transaction-end
`ENVCHANGE` tokens (types 9/10/12/17) to clear `TransactionState` so `has_active_transaction()`
matches server `@@TRANCOUNT` even after error 3981.

**Authoritative source.** Empirical measurement on live SQL Server 2025 (`17.0.4025.3`);
`Microsoft.Data.SqlClient` (`TdsParser.cs` `WriteMarsHeaderData`, which writes
`IncrementAndObtainOpenResultCount`).

**Pinned by.** `mssql-tds/tests/test_mars_live.rs` +
`live_mars_shared_transaction_visibility_and_error_3981`; SqlClient's counts by
`mssql-mock-tds/tests/sqlclient_reference.rs` +
`sqlclient_reads_plain_typed_error_and_mars_responses`.

## MS-TDS 2.2.5.4.3 / 2.2.7.4 — `INTNTYPE` columns without `fNullable`

**What the spec says / leaves open.** `[MS-TDS] 2.2.5.4.3` gives `INTNTYPE` (`0x26`) values a
length byte and says nullable values use it, while `2.2.5.4.2` returns non-nullable values with
fixed-length types such as `INT4TYPE`. Neither section nor the `COLMETADATA` `fNullable` flag in
`2.2.7.4` says how a client reads an `INTNTYPE` column whose `fNullable` is `0`.

**What really happens.** `Microsoft.Data.SqlClient` derives each column's row encoding from
`fNullable` and reads a non-nullable `INTNTYPE` column as its fixed-length counterpart. It then
takes the length byte as data — an `int` value of `1` arrives as `260` — and fails on the leftover
byte with "Internal connection fatal error. Error state: 15, Token : 0".

**Resolution (what we do).** `mssql-mock-tds` sets `fNullable` on every column it describes: each
uses a length-prefixed type and can carry `NULL`.

**Authoritative source.** `Microsoft.Data.SqlClient` (`TdsParser.cs`:
`col.TdsType = col.IsNullable ? col.MetaType.NullableType : col.MetaType.TDSType`), observed with
`Microsoft.Data.SqlClient` 8.0.0 against `mssql-mock-tds`.

**Pinned by.** `mssql-mock-tds/src/protocol.rs` + `test_select_one_result`,
`string_column_metadata_carries_the_sql_latin1_collation`;
`mssql-mock-tds/tests/sqlclient_reference.rs` +
`sqlclient_reads_plain_typed_error_and_mars_responses`.

## MS-TDS 2.2.6.4 — LOGIN7 `PacketSize` with MARS over TLS

**What the spec says / leaves open.** `[MS-TDS] 2.2.6.4` lets the client request any `PacketSize`,
and the server answers with the size it grants in a packet-size `ENVCHANGE`. `[MC-SMP] 2.2.1` adds a
16-byte header to every packet a MARS session sends. Neither spec bounds the packet size of an
encrypted connection, nor says what happens when the packet and its SMP header exceed the 16,384
bytes of plaintext one TLS record carries (RFC 8446 5.1).

**What really happens.** On an encrypted connection SQL Server grants 16,384 to requests of 16,385,
24,000 and 32,767, and 16,192 to requests of 16,368, 16,369, 16,383 and 16,384; 8,000 is granted as
asked. Without MARS every granted size works. With MARS, a granted 16,384 makes each full-size
packet a 16,400-byte SMP frame, and the server resets the connection (`WSAECONNRESET`) on the first
one, while 16,192 works. Microsoft.Data.SqlClient refuses the same MARS connections before sending,
with SNI error 32 ("Packet size too large for SSL Encrypt/Decrypt operations"), for every request
above 16,384. A 16,400-byte frame cannot fit in one TLS record, and SQL Server rejects a frame split
across records (`MC-SMP 2.1`).

**Resolution (what we do).** When MARS is enabled and traffic stays encrypted after login
(`Mandatory` or `Strict`), LOGIN7 requests at most 16,368 bytes, the record size less the SMP
header, so the server never grants 16,384. Every other connection requests the configured size.

**Authoritative source.** Empirical, `mcr.microsoft.com/mssql/server:2025-latest`: `mssql-tds` and
Microsoft.Data.SqlClient 8.0.0 (`Encrypt=Mandatory`, `TrustServerCertificate`), MARS off and on,
requesting 8,000, 16,368, 16,369, 16,383, 16,384, 16,385, 24,000 and 32,767, each sending a 1 MiB
batch and reading a 4 MiB value. With the cap, every MARS request size works.

**Pinned by.** `mssql-tds/src/message/login.rs` + `mars_over_tls_caps_the_requested_packet_size`,
`login7_requests_the_model_packet_size`.

## MS-TDS 2.2.7.9 — `ENVCHANGE` type 17 (`TransactionEnded`) payload layout

**What the spec says / leaves open.** The `ENVCHANGE` type table in `[MS-TDS] 2.2.7.9` specifies
type 17 (`Transaction ended`) with `NEWVALUE` = `0` (empty `B_VARBYTE`) and `OLDVALUE` = 8-byte
little-endian transaction descriptor — identical to types 9 (`CommitTransaction`), 10
(`RollbackTransaction`), and 12 (`DefectTransaction`). However, an explanatory note later in the
same section lists type 17 alongside types carrying `NEWVALUE`, contradicting the table.

**What really happens.** SQL Server emits `NEWVALUE` as length `0` and `OLDVALUE` as the 8-byte
little-endian descriptor of the transaction that ended. Every production reference driver parses
type 17 identically to `CommitTransaction`/`RollbackTransaction`/`DefectTransaction`.

**Resolution (what we do).** Parse `EnvChangeTokenSubType::TransactionEnded` (17) with empty
`NEWVALUE` (returning `0`) and 8-byte LE `OLDVALUE`, and update the transaction descriptor to `0`
(under MARS, via CAS matching `OLDVALUE` against the active descriptor).

**Authoritative source.** `Microsoft.Data.SqlClient` (`TdsParser.cs` `ProcessEnvChange` case
`TransactionEnded`), `microsoft/go-mssqldb` (`tds.go` `envTransactionEnded`), and `FreeTDS`
(`token.c` `TDS_ENV_ENDTRANS`).

**Pinned by.** `mssql-tds/src/token/parsers/envchange_parser.rs` +
`test_parse_transaction_ended_fixed_bytes`, `test_parse_transaction_ended_rejects_nonempty_new_value`;
`mssql-tds/src/connection/execution_context.rs` + `test_transaction_ended_env_change_clears_descriptor`;
`mssql-tds/src/connection/mars.rs` + `transaction_state_cas_and_ambiguous_batch_begin`.

## MS-TDS 2.2.7.9 — Environment `ENVCHANGE`s under MARS

**What the spec says / leaves open.** `[MS-TDS] 2.2.7.9` describes `ENVCHANGE` as the server's
notification that the environment changed (Database 1, Language 2, CharacterSet 3, SqlCollation 7),
so a client applies each one as it reads it. The spec is silent on MARS, where several requests share
one connection environment and the client reads their responses in an order it chooses.

**What really happens.** Each MARS request runs on a copy of the connection's environment taken when
it starts and, when it ends, copies **all** of it back, whether it changed anything or not ("clone"
and "merge" in the SQL Server team's description, *Introducing Multiple Active Result Sets (MARS)
(2)*, 2006). No `ENVCHANGE` reports that copy-back, so the request that ends last decides. On SQL
Server 2025, with one request stalled on SMP flow control while a second runs to its end and the
first is then read: a plain `SELECT` ending last undoes the second's `USE tempdb` (`master`); a
`SET LANGUAGE Deutsch` batch ending last keeps `Deutsch` but undoes the `USE` (`master`, `Deutsch`); a
`USE tempdb` batch ending last undoes the second's `SET LANGUAGE` (`tempdb`, `us_english`). When the
`USE` batch ended before the `SET LANGUAGE` batch started but was read after it, the server holds
both changes (`tempdb`, `Deutsch`). The same in three runs.

**Resolution (what we do).** A batch's environment `ENVCHANGE`s stay with its session until its
final `DONE`, which publishes only the fields the batch changed. Each request's interval, from
admission to the end of its response, is stamped; a change whose interval overlapped another
request's, and any response abandoned unread, leave the environment uncertain while the change read
last stays published. Only a command admitted while no other request runs asks the server
(`SELECT DB_NAME(), @@LANGUAGE`) before it is sent; inside a transaction the environment stays
uncertain until a command after it. A per-database answer shared across sessions, the Always
Encrypted describe cache, is kept only from a request that overlapped no other: a sibling that
already ended on the server may have switched the database while its response is still unread, which
nothing the client has read shows.

**Authoritative source.** Live SQL Server 2025 (`test_mars_live::live_mars_environment_follows_the_request_that_ends_last`);
SQL Server team, *Introducing Multiple Active Result Sets (MARS) (2)*,
<https://techcommunity.microsoft.com/blog/sqlserver/introducing-multiple-active-result-sets-mars-2/383111>.

**Pinned by.** `mssql-tds/src/connection/mars.rs` (`SharedEnvState`, `RequestInterval`,
`resync_uncertain_env_if_needed`, `cache_describe`) + `shared_env_state_publishes_only_the_fields_a_batch_changed`,
`environment_changes_race_requests_whose_intervals_overlap`,
`describes_are_shared_only_while_the_connection_stays_in_their_database`;
`mssql-tds/src/connection/tds_client/tests/mars_always_encrypted.rs` +
`a_describe_made_beside_another_request_is_not_shared`; `mssql-tds/tests/test_mars.rs` +
`mock_mars_change_beside_a_running_request_is_resynced_once_alone`,
`mock_mars_batch_publishes_only_the_settings_it_changed`, `mock_mars_isolated_changes_are_final`;
`mssql-tds/tests/test_mars_live.rs` + `live_mars_environment_follows_the_request_that_ends_last`.

## MC-SMP 2.1 — SMP frames over a TLS-encrypted connection

**What the spec says / leaves open.** `[MC-SMP] 2.1` layers SMP "above existing reliable transport
mechanisms" and defines it as transport-independent, so a peer should parse frames out of a byte
stream. With `[MS-TDS]` encryption the stream under SMP is TLS, and neither spec says how SMP frames
may fall across TLS records.

**What really happens.** SQL Server parses each TLS record on its own. A record must hold whole SMP
frames, at most the negotiated packet size plus the 16-byte SMP header in total. Otherwise SQL Server
resets the connection (`WSAECONNRESET`):
- A frame split across records fails, even when it is written alone.
- A record holding more than one packet of whole frames fails. At packet size 8,000, records of whole
  frames up to 8,016 bytes work and 8,032 bytes fail; at 4,096, 4,112 work and 4,128 fail.

Small records holding several frames work, for example seven `SYN`s and a `DATA` frame (238 bytes),
or a `SYN` and seven `DATA` frames (898 bytes). Over plaintext TCP any number of frames per write
works. A frame longer than 16,384 bytes cannot fit in one record; see `MS-TDS 2.2.6.4`. Resets once
blamed on any record holding more than one frame were out-of-order `SYN`s (`MC-SMP 3.3.2.2`).

**Resolution (what we do).** `SmpDriver` coalesces queued frames into one write only when
`Stream::is_tls()` is false. Over TLS every frame, including graceful-shutdown `FIN`s, is written
alone, and MARS over TLS requests a packet size whose frames fit one record (`MS-TDS 2.2.6.4`), so
each record carries exactly one whole frame.

**Authoritative source.** Empirical, `mcr.microsoft.com/mssql/server:2025-latest` with the Windows
Schannel engine: 15 concurrent MARS requests, each sending 40 KB batches, with frames coalesced up to
a byte limit or records capped below a frame, at packet sizes 4,096 and 8,000; tcpdump captures of
the client's record sizes.

**Pinned by.** `mssql-tds/src/connection/transport/smp/driver.rs` +
`tls_streams_never_share_a_write_between_frames`, `tls_shutdown_writes_each_fin_alone`,
`queued_frames_share_one_write_and_one_flush`; `mssql-tds/src/message/login.rs` +
`mars_over_tls_caps_the_requested_packet_size`.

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
client-to-server throughput is unchanged.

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
beyond their base windows. One queued ACK per session is stamped with the latest window. Every
other peer, including Azure SQL Database's fixed `12.0` version, keeps the spec default of 4 packets
and an ACK every 2, and never grows.

**Authoritative source.** Empirical measurement against `mcr.microsoft.com/mssql/server`
`2017-latest`, `2019-latest`, `2022-latest`, and `2025-latest`.

**Pinned by.** `mssql-tds/src/connection/transport/smp/session.rs` +
`wide_window_admits_full_credit_and_acks_every_quarter`,
`retrieving_everything_sent_always_leaves_peer_credit`,
`one_queued_ack_per_session_carries_the_latest_window`,
`fast_reader_grows_its_window_and_acks_less_often`, `growth_needs_32_mib_per_second_of_payload`,
`growth_is_advertised_at_once_even_off_the_ack_schedule`,
`growth_pool_is_conserved_across_sessions`;
`mssql-tds/src/connection/transport/smp/driver.rs` +
`wide_receive_window_streams_without_acks_and_acks_every_quarter`,
`fast_reader_advertises_a_grown_window`, `slow_reader_keeps_its_base_window`;
`mssql-tds/src/connection/mars.rs` + `recv_window_targets_bytes_only_on_verified_servers`,
`grown_sessions_are_closed_instead_of_cached`;
live `mssql-tds/tests/test_mars_live.rs` on each version, including
`live_mars_large_reads_grow_per_request_and_keep_growth_per_lease` and
`live_mars_interleaved_large_reads_share_window_growth`.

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

**Resolution (what we do).** `SessionTable::allocate_sid` hands out SIDs in sequence from 0 and, after
they wrap, the next free SID. `SmpMultiplexer::open_session` allocates the SID and queues its `SYN`
under the same lock, so `SYN`s reach the wire in SID order. Queuing the `SYN` after releasing that
lock let concurrent opens overtake each other (for example `SYN` 1 ahead of `SYN` 0), and SQL Server
closed up to one connection in three that opened four sessions at once, with or without TLS.

**Authoritative source.** Empirical, `mcr.microsoft.com/mssql/server:2025-latest`, plaintext and
TLS: tcpdump captures of the resets; SID allocation forced to start at 5, 65,530 or 100 counting
down, to step by 2, and to reuse the lowest free SID; 99,000 sessions on one connection across the
wrap. Reference driver: `dotnet/SqlClient`
`src/Microsoft.Data.SqlClient/src/Microsoft/Data/SqlClient/ManagedSni/SniMarsConnection.netcore.cs`
(`CreateMarsSession`) and `SniMarsHandle.netcore.cs` (its constructor sends `SMUX_SYN`).

**Pinned by.** `mssql-tds/src/connection/transport/smp/driver.rs` +
`contended_opens_send_their_syns_in_sid_order`; `mssql-mock-tds/src/smp.rs` +
`syn_skipping_ahead_of_the_next_new_sid_is_rejected`. The mock enforces the rule for every MARS
test.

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
