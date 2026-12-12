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
| `MS-TDS` | `2.2.1.7` | A cancelled MARS batch's transaction and environment | SQL Server rolls back a transaction a MARS batch began when the batch ends, `ATTENTION` included, but the batch's `USE` still lands, so a cancelled response is skipped unparsed with the environment left uncertain and session recovery disabled, and no `@@TRANCOUNT` probe |
| `MS-TDS` | `2.2.1.7` | The answer to a withdrawn message | SQL Server answers a withdrawn SQL batch with a single `DONE_ERROR` but a withdrawn bulk load's data with `INFO` 3621 first, so a withdrawal settles on a `DONE_ERROR` after nothing but `INFO` tokens, and any other answer retires the connection |
| `MS-TDS` | `2.2.1.7` / `3.2.5.9` | The reset acknowledgment of a cancelled carrier | SQL Server sends ENVCHANGE 18 ahead of DONE_ATTN, and may finish a request an ATTENTION follows at once before acknowledging it; `mssql-mock-tds` cancels at once and sends the acknowledgment a cancelled request still owes ahead of its DONE_ATTN |
| `MS-TDS` | `2.2.3.1.2` | `RESETCONNECTION` with cached idle MARS `[MC-SMP]` sessions | Pre-existing idle cached SMP sessions survive `RESETCONNECTION` carried on another SID and remain usable for concurrent requests without needing `FIN` |
| `MS-TDS` | `2.2.5.3.2` | MARS `ALL_HEADERS` `OutstandingRequestCount` | `mssql-mock-tds` checks the Transaction Descriptor header's presence and size, not its values: `Microsoft.Data.SqlClient` sends its open-result count, so a second concurrent autocommit reader carries `2` |
| `MS-TDS` | `2.2.5.3.2` / `2.2.6.9` | MARS `ALL_HEADERS` `OutstandingRequestCount`, errors 3981 and 3988 | Send `OutstandingRequestCount = 1`; `TM_COMMIT` while another MARS session has a pending multi-packet result fails with error 3981 and terminates the server transaction (`@@TRANCOUNT = 0`) with a transaction-end `ENVCHANGE`, and a `TM_BEGIN` outside a transaction fails with 3988 and begins nothing; transaction requests first wait for finished requests whose response's last packet is still owed |
| `MS-TDS` | `2.2.5.3.3` | Rejecting a Trace Activity header below TDS 7.4 | The spec names no error; `mssql-mock-tds` answers with its own stand-in, ERROR 50000 and `DONE_ERROR`, keeps the connection and records the violation; SQL Server's error is unverified |
| `MS-TDS` | `2.2.5.4.3` / `2.2.7.4` | `INTNTYPE` columns without `fNullable` | Set `fNullable` on `INTNTYPE` columns; `Microsoft.Data.SqlClient` reads a non-nullable `INTNTYPE` column as fixed-length and misreads its length byte as data |
| `MS-TDS` | `2.2.6.4` | LOGIN7 `PacketSize` with MARS over TLS | An encrypted SQL Server grants 16,384 to larger requests and then resets a MARS connection on its first 16,400-byte SMP frame, so MARS over TLS requests at most 16,368 |
| `MS-TDS` | `2.2.7.9` | `ENVCHANGE` type 17 (`TransactionEnded`) payload layout | `NEWVALUE` is 0 bytes and `OLDVALUE` is the 8-byte LE ended transaction descriptor (matching the section table, not the contradictory prose note) |
| `MS-TDS` | `2.2.7.9` | Environment `ENVCHANGE`s under MARS | Every MARS request copies its whole environment back to the connection when it ends, changed or not, with no `ENVCHANGE` for that overwrite; a batch publishes only the fields it changed, a change whose request overlapped another's leaves the environment uncertain, and only a request admitted alone asks the server; the shared describe cache keeps only answers from a request that overlapped no other, and a cached SET option is final only from such a request |
| `MC-SMP` | `2.1` | SMP frames over TLS records and named-pipe messages | SQL Server parses each TLS record, and each message on its message-type named pipes, as whole SMP frames totalling at most one packet plus its SMP header, and drops the connection otherwise, so over TLS and named pipes each frame is written alone |
| `MC-SMP` | `3.1.3.1` / `3.1.5.2.3` | Receive window wider than the initial four packets | SQL Server 2017–2025 honor a client `WNDW` of up to 1024 packets, and each client ACK costs the server sending time; MARS starts at ~512 KiB of credit, grows to ~8 MiB and ACKs every half window while a reader keeps up, keeps a grown session's window for the next request through the session cache, and keeps 4 packets / ACK every 2 for other peers |
| `MC-SMP` | `3.1.4.4` | `FIN` on a session whose request is still running | SQL Server kills the server session and fails the connection's next request with Msg 596, so a session whose request may still run is cancelled, withdrawn or read to its end instead, and the connection is retired, never recovered, when that cannot be done |
| `MC-SMP` | `3.3.2.2` | SID of a new session | SQL Server closes the connection on a `SYN` whose SID skips past one above the highest SID opened (closed lower SIDs may be reused), so SIDs are allocated in sequence and each `SYN` is queued under the allocation lock |

## MS-TDS 2.2.1.7 — A cancelled MARS batch's transaction and environment

**What the spec says / leaves open.** `[MS-TDS] 2.2.1.7` lets a client cancel a request with
`ATTENTION` and read to the acknowledgement. It does not say what becomes of a transaction the
cancelled request began, or of an environment change it made before the cancellation, and
`[MC-SMP]` adds nothing for MARS.

**What really happens.** A transaction begun by a MARS batch is scoped to the batch, and SQL Server
rolls it back when the batch ends, also when `ATTENTION` ends it. On SQL Server 2025:
- `BEGIN TRAN; WAITFOR DELAY ...` and `USE tempdb; BEGIN TRAN; WAITFOR DELAY ...`, each cancelled
  with `ATTENTION` after 1 s, leave `@@TRANCOUNT` at 0 on the connection.
- A batch that ends normally with its transaction open gets Msg 3997 ("A transaction that was started
  in a MARS batch is still active at the end of the batch. The transaction is rolled back.").
- The cancelled batch's `USE tempdb` still lands in the connection's environment.

Two rounds each. The SQL Server documentation calls these batch-scoped transactions.

**Resolution (what we do).** A cancelled MARS response can be skipped without parsing, because no
transaction its batch began survives the cancellation, so the settlement sends no `@@TRANCOUNT`
probe. The skipped tokens may have changed the environment, so it is left uncertain and the next
request admitted alone asks the server (`MS-TDS 2.2.7.9`). They may also have carried session state,
so session recovery is disabled for the connection. Two dropped requests still retire the connection,
since what they did to the shared transaction is unknown:
- one that ran inside the shared transaction or changed it;
- a transaction manager request.

**Authoritative source.** Live SQL Server 2025 (`mcr.microsoft.com/mssql/server:2025-latest`), TLS
off: a `TdsRequest` ran each batch with a 1 s command timeout, so the driver sent `ATTENTION` and
drained to `DONE_ATTN`; the primary then read `@@TRANCOUNT` and `DB_NAME()`. SQL Server
documentation, *Transactions (Transact-SQL)*, "Batch-scoped transactions",
<https://learn.microsoft.com/sql/t-sql/language-elements/transactions-transact-sql>.

**Pinned by.** `mssql-tds/src/connection/mars.rs` (`settle_session`, `invalidate_skipped_response`,
`settle_dropped_session`) + `mssql-tds/tests/test_mars.rs`
`mock_mars_interrupted_execute_settles_its_session_with_attention`,
`mock_mars_primary_command_dropped_before_its_response_settles_its_session`;
`mssql-tds/tests/test_mars_live.rs` +
`live_mars_dropped_running_requests_are_cancelled_without_a_fin`.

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
`test_mars_live::live_mars_request_dropped_mid_send_is_withdrawn` (a 16 MiB batch dropped while it
was sent) and `live_mars_bulk_copy_dropped_before_or_during_its_data_is_settled` (a bulk copy
dropped while its source stalled after 20,000 rows), whose answer was captured in a driver trace.

**Pinned by.** `mssql-tds/src/connection/transport/network_transport.rs` (`answers_withdrawal`,
`drain_unparsed`) + `a_smp_session_holding_part_of_a_message_is_withdrawn` (the captured answer,
split across packets), `an_oversized_withdrawal_answer_is_refused`; `mssql-tds/tests/test_mars_live.rs`
+ the two tests above.

## MS-TDS 2.2.1.7 / 3.2.5.9 — The reset acknowledgment of a cancelled carrier

**What the spec says / leaves open.** `[MS-TDS] 2.2.3.1.2` has the server reset the connection
before it processes a request whose first packet carries RESETCONNECTION or
RESETCONNECTIONSKIPTRAN, and `2.2.7.9` acknowledges the reset with ENVCHANGE type 18. An ATTENTION
cancels a request already sent (`2.2.1.7`): the server answers with an attention acknowledgment, a
DONE with DONE_ATTN (`3.3.5.9`), and the client discards the response's data up to it (`3.2.5.9`).
No section says whether a request cancelled before its response starts still sends the reset
acknowledgment, or where.

**What really happens.** SQL Server resets the session and sends ENVCHANGE type 18 ahead of the
DONE_ATTN however soon the ATTENTION follows the request, from 0 ms after the send to 500 ms into a
WAITFOR. A temporary table created before the reset is gone afterwards, and the connection stays
usable. A response that has started already led with the acknowledgment, and the DONE_ATTN does
not repeat it. An ATTENTION sent 0 ms after the request does not always cancel it: in 3 of 100
such cancels of a 3-second WAITFOR, with or without a reset bit, the server ran the WAITFOR to its
end and only then acknowledged the ATTENTION, still after the reset acknowledgment where one was
owed. Against a 5-second WAITFOR or a long result set, 9 of 172 such cancels outlasted the
client's 5-second attention timeout, which retired the connection.

**Resolution (what we do).** `mssql-mock-tds` sends the acknowledgment a cancelled request still
owes ahead of the DONE_ATTN, in both engines: for a batch, RPC or BEGIN cancelled before its
response starts, including a delayed attention acknowledgment. A BEGIN whose first part went out,
or a request answered before its ATTENTION, owes none. A request withdrawn by EOM | IGNORE is
ignored, its reset included (`2.2.1.7`), and owes none either. The mock cancels a delayed response
at once; it does not model the server finishing a request before acknowledging an early ATTENTION.
A live test that cancels a running request waits until the server runs it.

**Authoritative source.** LocalDB 17.0.4025.3 (SQL Server 2025) with `mssql-tds`. Under MARS, with
RESETCONNECTION, cancelled 0–50 ms after the send or 500 ms into a WAITFOR: the client parsed the
ENVCHANGE before the attention acknowledgment. Without MARS, with both reset bits: all 96 cancels
from 1 to 500 ms after the send, during a WAITFOR or a result set, settled the reset through the
cancel's drain, which ends at DONE_ATTN, and kept the connection. Of 272 cancels sent 0 ms after
the request, 212 of them carrying a reset, 260 were acknowledged at once, and the other 12 are the
deferrals above.

**Pinned by.** `mssql-mock-tds/src/smp.rs` (`abort_in_flight`, `dispatch_response`) +
`a_cancelled_request_still_acknowledges_its_reset`; `mssql-mock-tds/src/server.rs`
(`wait_out_delay_or_attention`) + `a_cancelled_request_still_acknowledges_its_reset`;
`mssql-tds/tests/test_reset_connection.rs` + `cancelled_request_still_acknowledges_its_reset`,
against live SQL Server; `mssql-tds/src/connection/tds_client/response.rs`
(`apply_attention_settlement`) + `mssql-tds/tests/test_mars.rs`
`mock_mars_reset_is_settled_however_its_carrier_ends`, whose carriers cancelled or timed out before
the acknowledgment keep the connection, on the MARS primary, a request and a lease;
`mssql-tds/tests/test_mars_live.rs` + `live_mars_cancelled_reset_carrier_settles_its_reset`, against
live SQL Server under MARS, cancelled before its first row and after it, on a request, the primary
and a lease.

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

## MS-TDS 2.2.5.3.2 — MARS `ALL_HEADERS` `OutstandingRequestCount`

**What the spec says / leaves open.** `[MS-TDS] 2.2.5.3.2` defines `OutstandingRequestCount` as the
number of requests currently active on the connection, and says "The TransactionDescriptor MUST be
0, and OutstandingRequestCount MUST be 1 if the connection is operating in AutoCommit mode." It does
not say how the two combine under MARS, where several autocommit requests can be active at once.

**What really happens.** `Microsoft.Data.SqlClient` writes its count of open results: under MARS, a
second concurrent autocommit reader carries `2`, and a batch sent once both readers are closed
carries `1` again.

**Resolution (what we do).** `mssql-mock-tds` records each request's `(TransactionDescriptor,
OutstandingRequestCount)` in `transaction_descriptor_headers` and checks that the header is present,
once, and 18 bytes long (`2.2.5.3`, `2.2.5.3.2`), but not its values: a count above `1` in autocommit
is tolerated, and a test that expects particular values asserts them itself. The descriptor is not
checked either, since the mock does not model transactions begun in T-SQL.

**Authoritative source.** `Microsoft.Data.SqlClient` (`TdsParser.cs` `WriteMarsHeaderData`, which
writes `IncrementAndObtainOpenResultCount`), observed with `Microsoft.Data.SqlClient` 8.0.0 against
`mssql-mock-tds`.

**Pinned by.** `mssql-mock-tds/src/protocol.rs` (`check_request_body`);
`mssql-mock-tds/src/smp.rs` + `every_request_body_rule_is_checked` (its "batch,
OutstandingRequestCount 2" row); `mssql-mock-tds/tests/sqlclient_reference.rs` +
`sqlclient_reads_plain_typed_error_and_mars_responses`, whose MARS connection carries `(0, 2)` and
records no violation.

## MS-TDS 2.2.5.3.2 / 2.2.6.9 — MARS `ALL_HEADERS` `OutstandingRequestCount`, errors 3981 and 3988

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
transaction-end `ENVCHANGE`. A `TM_BEGIN` outside a transaction in the same situation fails with
error 3988 (`class 16`, "New transaction is not allowed because there are other threads running
in the session.") and begins nothing (`@@TRANCOUNT = 0`).

**Resolution (what we do).** Send `OutstandingRequestCount = 1` with the active connection-scoped
`TransactionDescriptor` (synchronized under `txn_barrier`) and rely on server transaction-end
`ENVCHANGE` tokens (types 9/10/12/17) to clear `TransactionState` so `has_active_transaction()`
matches server `@@TRANCOUNT` even after error 3981. A request whose final `DONE` was read can
still owe the packet framing it (`SmpSettlement::Tail`) and settles in the background;
`mssql-tds` transaction requests wait for every such settlement before taking `txn_barrier`
(a request read to its end hands its session over there), and settle or read their own
response's tail before another transaction request can start. Requests the application still
holds are not waited for and get the server's error, as with `msodbcsql`. That the server counts
such a request as pending is modeled by the mock's `empty_eom_delay`, not measured: a live sweep
of responses sized across one packet saw none end with its last packet still owed. The mock
answers a `TM_BEGIN` outside a transaction with 3988 wherever it answers `TM_COMMIT` with 3981; a
`TM_BEGIN` inside one was not measured and is answered as usual.

**Authoritative source.** Empirical measurement on live SQL Server 2025 (`17.0.4025.3`, the 3988
case on its LocalDB edition); `Microsoft.Data.SqlClient` (`TdsParser.cs` `WriteMarsHeaderData`,
which writes `IncrementAndObtainOpenResultCount`).

**Pinned by.** `mssql-tds/tests/test_mars_live.rs` +
`live_mars_shared_transaction_visibility_and_error_3981` and
`live_mars_begin_beside_a_pending_result`; SqlClient's counts by
`mssql-mock-tds/tests/sqlclient_reference.rs` +
`sqlclient_reads_plain_typed_error_and_mars_responses`; the mock's 3988 by
`mssql-mock-tds` `smp::tests::begin_outside_a_transaction_while_another_request_has_unsent_output_fails_with_3988`
and `mssql-tds/tests/test_mars.rs` + `mock_mars_begin_beside_a_held_pending_result_fails_with_3988`;
the settling tail by `mock_mars_transaction_requests_wait_for_finished_responses`,
`mock_mars_session_lease_transaction_request_reads_its_response_end` and
`mock_mars_shared_transaction_begin_commit_rollback` (each response-end shape), and by
`mssql-py-core` `async_connection::tests::mars_commit_and_rollback_wait_for_a_settling_session`.
`live_mars_commit_right_after_reads_ending_near_packet_boundaries` reports how many of its
responses ended with their last packet still owed.

## MS-TDS 2.2.5.3.3 — Rejecting a Trace Activity header below TDS 7.4

**What the spec says / leaves open.** `[MS-TDS] 2.2.5.3.3` forbids a client to send a Trace
Activity header when the negotiated TDS version is below 7.4, and says the server "MUST reject the
request with a TDS protocol error". The spec defines no such error, neither number, class nor
message; `3.3.5.9` only says a request that fails gets an error message and the server stays
logged in.

**What really happens.** Not measured: SQL Server's error for such a request is unverified.

**Resolution (what we do).** `mssql-mock-tds` records the violation and answers the request with
its own stand-in, without running it: ERROR 50000, class 16, "TDS protocol error: a Trace Activity
header below TDS 7.4 (MS-TDS 2.2.5.3.3)", then `DONE_ERROR`. The connection stays open. A test
asserts the rejection and the recorded violation, not the stand-in's number or text.

**Authoritative source.** `[MS-TDS]` `2.2.5.3.3` and `3.3.5.9`. SQL Server's behavior is
unmeasured.

**Pinned by.** `mssql-mock-tds/src/protocol.rs` (`TRACE_ACTIVITY_REJECTION`,
`check_request_body`); `mssql-mock-tds/src/smp.rs` + `every_request_body_rule_is_checked` (its
three "under TDS 7.3" rows) and `every_reset_carrying_request_is_acknowledged_first`;
`mssql-mock-tds/tests/raw_peer.rs` + `raw_peer_frames_follow_every_mc_smp_receive_rule`.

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
(`SELECT DB_NAME(), @@LANGUAGE, CAST(NULL AS varchar(1))`) before it is sent: the cast takes the
database's default collation, and its column metadata carries the same five bytes `ENVCHANGE`
type 7 (`SqlCollation`) reports, as checked live for a SQL collation and a Windows one. Inside a
transaction the environment stays
uncertain until a command after it. A per-database answer shared across sessions, the Always
Encrypted describe cache, is kept only from a request that overlapped no other: a sibling that
already ended on the server may have switched the database while its response is still unread, which
nothing the client has read shows. SET options other than `LANGUAGE`, `TEXTSIZE` among them, have no
`ENVCHANGE` type at all, so a binding that caches one it sent asks `TdsClient::has_run_alone()`: the
SET is final only if the request that ran it overlapped no other.

**Authoritative source.** Live SQL Server 2025 (`test_mars_live::live_mars_environment_follows_the_request_that_ends_last`),
which covers `USE` and, of the SET options, only `SET LANGUAGE`; the ODBC e2e variations 66 and 67
(`mssql-odbc/tests/e2e/tests/attributes_test.cpp`: `SetTxnIsolationAgainAfterMarsCopyBack`,
`MaxLengthIsSetAgainAfterMarsCopyBack`), which measure the same copy-back for the transaction isolation
level and `TEXTSIZE` on SQL Server 2025, through `mssql-odbc` and msodbcsql 18.07.0001;
SQL Server team, *Introducing Multiple Active Result Sets (MARS) (2)*,
<https://techcommunity.microsoft.com/blog/sqlserver/introducing-multiple-active-result-sets-mars-2/383111>;
Microsoft Learn, *Enabling Multiple Active Result Sets*, "SQL Server batch execution environment": the
environment every batch receives a copy of includes SET options (for example `ANSI_NULLS`,
`DATE_FORMAT`, `LANGUAGE`, `TEXTSIZE`), and once the batch's execution finishes its settings are copied
back into the connection's default environment,
<https://learn.microsoft.com/en-us/sql/connect/ado-net/sql/enable-multiple-active-result-sets>.

**Pinned by.** `mssql-tds/src/connection/mars.rs` (`SharedEnvState`, `RequestInterval`,
`resync_uncertain_env_if_needed`, `cache_describe`) + `shared_env_state_publishes_only_the_fields_a_batch_changed`,
`environment_changes_race_requests_whose_intervals_overlap`,
`describes_are_shared_only_while_the_connection_stays_in_their_database`,
`a_lease_has_run_alone_until_another_request_overlaps_it`;
`mssql-tds/src/connection/tds_client/tests/mars_always_encrypted.rs` +
`a_describe_made_beside_another_request_is_not_shared`; `mssql-tds/tests/test_mars.rs` +
`mock_mars_change_beside_a_running_request_is_resynced_once_alone`,
`mock_mars_primary_has_run_alone_until_another_request_overlaps_its_command`,
`mock_mars_batch_publishes_only_the_settings_it_changed`, `mock_mars_isolated_changes_are_final`,
`mock_mars_uncertain_environment_is_resynced_before_the_next_request`;
`mssql-tds/tests/test_mars_live.rs` + `live_mars_environment_follows_the_request_that_ends_last`,
`live_mars_resync_reports_the_collation_of_the_database_it_finds`.

## MC-SMP 2.1 — SMP frames over TLS records and named-pipe messages

**What the spec says / leaves open.** `[MC-SMP] 2.1` layers SMP "above existing reliable transport
mechanisms", TCP and named pipes among them (SQL Server supports both, footnote <1>), and defines it
as transport-independent, so a peer should parse frames out of a byte stream. With `[MS-TDS]`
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
works. A frame longer than 16,384 bytes cannot fit in one record; see `MS-TDS 2.2.6.4`. Resets once
blamed on any record holding more than one frame were out-of-order `SYN`s (`MC-SMP 3.3.2.2`).

SQL Server's named pipes are message-type: each client write is one message, which it reads on its
own under the same limit, without TLS too. At packet size 8,000, messages of whole frames up to
8,016 bytes work and 8,032 bytes fail: SQL Server closes the pipe, and the client's next read fails
with `ERROR_PIPE_NOT_CONNECTED` (233). Small messages holding several frames work, for example a
`SYN` and a 136-byte `DATA` frame (168 bytes), or two `FIN`s (32 bytes).

**Resolution (what we do).** `SmpDriver` coalesces queued frames into one write only when
`Stream::delimits_writes()` is false, as for a TCP stream. Over TLS and over named pipes every frame,
including graceful-shutdown `FIN`s, is written alone. That holds for a pipe that login-only TLS leaves
in the TDS 7.4 handshake wrapper too: the method has no default, and every wrapper reports the stream
it holds. MARS over TLS also requests a packet size whose frames fit one record (`MS-TDS 2.2.6.4`), so
each record carries exactly one whole frame.

**Authoritative source.** Empirical, `mcr.microsoft.com/mssql/server:2025-latest` with the Windows
Schannel engine: 15 concurrent MARS requests, each sending 40 KB batches, with frames coalesced up to
a byte limit or records capped below a frame, at packet sizes 4,096 and 8,000; tcpdump captures of
the client's record sizes. Named pipes: SQL Server 2025 LocalDB (17.0.4025.3) over its
`\\.\pipe\LOCALDB#…\tsql\query` pipe, unencrypted throughout since LocalDB does not support encryption:
live MARS requests with coalesced writes capped at 8,016, 8,032 and 8,040 bytes and uncapped.

**Pinned by.** `mssql-tds/src/connection/transport/smp/driver.rs` +
`tls_streams_never_share_a_write_between_frames`, `tls_shutdown_writes_each_fin_alone`,
`queued_frames_share_one_write_and_one_flush`, `named_pipes_never_share_a_message_between_frames`
(a message-type pipe server reading one message per read, the pipe bare and as login-only TLS leaves
it); `mssql-tds/src/connection/transport/network_transport.rs` +
`every_stream_wrapper_reports_whether_its_inner_stream_delimits_writes`;
`mssql-tds/src/connection/transport/named_pipes.rs` (`delimits_writes`);
`mssql-tds/src/message/login.rs` + `mars_over_tls_caps_the_requested_packet_size`.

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
as over plain TDS on SQL Server 2025, and 2.8× with TLS (`mssql-tds-bench`
`mars_workloads/big_send`).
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
session is stamped with the latest window. Every
other peer, including Azure SQL Database's fixed `12.0` version, keeps the spec default of 4 packets
and an ACK every 2, and never grows. With it, a 4 MiB read through a MARS request
(`mars_workloads/big_result`) runs at 535 / 354 MiB/s (TLS off / on) on SQL Server 2025, against
539 / 403 MiB/s over plain TDS.
Requests wait for SQL Server's send credit, as Microsoft ODBC Driver 18 does. A packet that
suspended for it is written on its sender's thread, and so is the next, which the same ACK admits,
so each ACK costs the client one thread wake rather than a hand-off to the multiplexer's task as
well.

**Authoritative source.** Empirical measurement against `mcr.microsoft.com/mssql/server`
`2017-latest`, `2019-latest`, `2022-latest`, and `2025-latest`. `mssql-tds-bench` measures the
shipped configuration: `native-perf pairs` runs `mars_workloads` with MARS off and on, and
`mars_overlap` with it on. The send window was measured on
SQL Server 2025 `17.0.5065.9` (Linux container, 16 CPUs), with a Linux client on the same VM over
loopback with TLS. It compared `mssql-tds` against Microsoft ODBC Driver 18 `18.7.2.1` at packet
sizes 8,000 and 16,368.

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
`grown_sessions_are_cached_with_their_growth_and_handed_out_first`,
`the_cache_keeps_the_grown_session_holding_the_most_growth`,
`a_grown_session_displaces_the_oldest_entry_of_a_full_cache`,
`a_cached_grown_session_the_server_closes_returns_its_growth`,
`session_clients_cache_their_grown_sessions`; `mssql-tds/tests/test_mars.rs` +
`mock_mars_sessions_advertise_the_window_their_server_version_earns` (major versions 10–19, on the
first connection and the one session recovery opens);
live `mssql-tds/tests/test_mars_live.rs` on each version, including
`live_mars_large_reads_keep_their_grown_window_across_requests` and
`live_mars_interleaved_large_reads_share_window_growth`. The send window:
`mssql-tds/src/connection/transport/smp/driver.rs` +
`send_blocks_at_window_and_wakes_on_ack_and_cancel_writes_zero_bytes`,
`a_send_suspended_for_the_peers_credit_is_written_inline`,
`a_wait_ended_by_an_ack_already_arrived_does_not_count`;
`mssql-tds/src/connection/transport/network_transport.rs` +
`a_message_waiting_for_credit_writes_what_each_ack_admits_inline`; and
`mssql-tds/tests/test_mars.rs` + `mock_mars_multi_packet_request_waits_for_send_window`, against
the mock's four packets and an ACK every two.

## MC-SMP 3.1.4.4 — `FIN` on a session whose request is still running

**What the spec says / leaves open.** `[MC-SMP] 3.1.4.4` lets the higher layer close an established
session at any time: SMP sends `FIN` and enters FIN SENT. `[MS-TDS] 2.2.1.7` cancels a request with
`ATTENTION`, or a partly sent one with `EOM | IGNORE`. Neither says what a `FIN` does to a request
the server is still running, or to a message it holds only part of.

**What really happens.** On SQL Server 2025, a `FIN` on a MARS session puts the server session (SPID)
in the kill state when the session's request is still running, or the server holds only part of its
message. The connection's next request, on any session, then fails with Msg 596 class 21 ("Cannot
continue the execution because the session is in the kill state"), after Msg 3980 when the message
was partly sent. The connection is closed and every sibling request is lost with it. Measured three
rounds each, with the next request about 2 ms after the `FIN`:
- a `USE tempdb; WAITFOR DELAY '00:00:03'` batch closed 500 ms in;
- an 8 MiB batch closed 3 ms into its send.

A `FIN` after the request completed on the server is harmless. A request closed that way never
completes later on a live connection.

**Resolution (what we do).** A session whose request may still run is never closed. The transport
records four facts that say whether it may:
- part of a message is sent;
- a response is owed whose final `DONE` has not been read;
- an `INSERT BULK` awaits its data;
- an `ATTENTION` is unacknowledged.

It settles the session from those facts with `ATTENTION`, a header-only `EOM | IGNORE`, or by reading
the packets that frame a final `DONE` already read. The connection is retired with no `FIN` when the
session cannot be settled: an `ATTENTION` is already outstanding, the transport failed, or the
settlement fails or runs out of time. Dropping such a session unsettled retires the connection too,
and a retired connection is never recovered. Graceful close is the one exception: it `FIN`s every
session once the connection is closed for good, when no later request can meet the kill state.

**Authoritative source.** Live SQL Server 2025 (`mcr.microsoft.com/mssql/server:2025-latest`), TLS
off: a temporary probe dropped a `TdsRequest` future mid-operation while the driver still closed such
sessions with `FIN`, then ran `SELECT DB_NAME()` on the primary 2 ms and 5 s later.

**Pinned by.** `mssql-tds/src/connection/transport/network_transport.rs` (`SmpSettlement`,
`smp_settlement`, `retire_if_request_may_be_active`) +
`dropping_a_smp_session_whose_request_may_run_retires_the_connection`,
`dropping_a_smp_session_after_its_connection_failed_still_retires_it`;
`mssql-tds/src/connection/transport/smp/driver.rs` + `a_requested_retirement_is_the_failure_reported`;
`mssql-tds/src/connection/mars.rs` (`on_physical_transport_failure`) +
`a_failure_asks_whether_the_connection_was_retired_under_the_lifecycle_lock`;
`mssql-tds/tests/test_mars.rs` + `mock_mars_interrupted_execute_settles_its_session_with_attention`,
`mock_mars_request_dropped_mid_send_is_withdrawn`,
`mock_mars_cleanup_that_does_not_settle_retires_the_connection`,
`mock_mars_lease_dropped_awaiting_its_cancel_retires_the_connection`; `mssql-mock-tds/src/smp.rs` +
`fin_while_a_request_is_active_is_recorded`, for the `fin_sids` and `fins_on_active_requests` records
those mock tests check; `mssql-tds/tests/test_mars_live.rs` +
`live_mars_dropped_running_requests_are_cancelled_without_a_fin`,
`live_mars_request_dropped_mid_send_is_withdrawn`,
`live_mars_bulk_copy_dropped_before_or_during_its_data_is_settled`.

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
