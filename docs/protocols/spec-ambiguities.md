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
| `MS-TDS` | `2.2.1.7` | The answer to a withdrawn message | SQL Server answers a clean withdrawn SQL batch with `DONE_ERROR` and a withdrawn bulk load with `INFO` 3621 + `DONE_ERROR`, but can emit `ERROR` 4002 on multi-packet RPC withdrawals and `ENVCHANGE` 10 (rollback) + `SESSIONSTATE` when withdrawing inside a transaction; unparsed withdrawal settles only on `[INFO*] DONE_ERROR` (<= 8 KiB) and any other answer fails settlement and retires the shared connection |
| `MS-TDS` | `2.2.3.1.2` | Server replies before a multi-packet request's `EOM` packet | LocalDB `17.0.4025.3` sent `0/428` (+ `0/17` extra runs) early replies before `EOM` (`ATTENTION` answered `16/16` in `~0.3 ms`); `open_session_settlement` treats inbound bytes while `mid_message` as `Unsettleable`, while continuation sends stay exempt from the empty-queue guard and `pre_stamp` tags at dequeue time defensively |
| `MS-TDS` | `2.2.5.3.2` | MARS `ALL_HEADERS` `OutstandingRequestCount` and error 3981 / 3988 modeling | `mssql-mock-tds` accepts counts above `1` in an 18-byte Transaction Descriptor header. Beside unsent output on another session it refuses `TM_COMMIT`, `TM_SAVE` and a savepoint `TM_ROLLBACK` (`3981` and the rollback `ENVCHANGE`), outer `TM_BEGIN` (`3988`) and a full `TM_ROLLBACK` with `fBeginXact` (rollback `ENVCHANGE`, then `3988`), and runs a full `TM_ROLLBACK`, as SQL Server 2025 did; it also refuses beside a request with nothing sent yet, which SQL Server waits for. |
| `MS-TDS` | `2.2.5.3.3` | Rejecting a Trace Activity header below TDS 7.4 | The spec names no error; `mssql-mock-tds` answers with its own stand-in, ERROR 50000 and `DONE_ERROR`, keeps the connection, and records the violation; SQL Server's error is unverified |
| `MS-TDS` | `2.2.5.4.3` / `2.2.7.4` | `INTNTYPE` columns without `fNullable` | Set `fNullable` on `INTNTYPE` columns in `mssql-mock-tds`; `Microsoft.Data.SqlClient` reads a non-nullable `INTNTYPE` column as fixed-length and misreads its length byte as data |
| `MS-TDS` | `2.2.5.5.1.6` | Padded `DECIMALN` and `NUMERICN` values | The mock accepts compact and zero-padded values within the declared length, and declared lengths below the precision's width, and checks the unscaled magnitude against precision, not the nominal storage width; it rejects sign byte 2 and noncanonical widths (6, 8, 10, 16), which SQL Server accepted. |
| `MS-TDS` | `2.2.5.5.1.8` | Date and time value ranges | The mock rejects dates after 9999-12-31, times of a day or more, `datetime` outside 1753-01-01 to 9999-12-31, and a `datetimeoffset` whose local time leaves years 0001 to 9999, in every container, as SQL Server 2025 did. |
| `MS-TDS` | `2.2.6.4` | `LOGIN7` length limit | The mock closes a `LOGIN7` once it exceeds the spec's 128K-1 bytes, without waiting for `EOM`; SQL Server 2025 LocalDB closed shorter ones (48,354 bytes and up), which the mock accepts; it doesn't cap `FEDAUTH_TOKEN` or requests |
| `MS-TDS` | `2.2.6.6` | `sp_prepare` column descriptions and `sp_prepexec` handles | Omission and `int` 1 both describe a single rowset without rows; `NULL` or zero yields error 214, even with `fDefaultValue`. A by-value handle yields 591 (state 52 or 53); both release a live OUTPUT handle with `>= 3` args, echo the request's handle name, and answer `590` on `NoExecFlag` |
| `MS-TDS` | `2.2.6.6` | RPC parameter name length | Count names in UTF-16 code units and reject names over 128 units before writing the RPC, which also keeps the `NoExecFlag`/`BatchFlag` counts `0xFE`/`0xFF` off the wire |
| `MS-TDS` | `2.2.6.9` | Transaction manager names | Prefix UTF-16LE names with their byte length and reject names over 32 UTF-16 code units before starting a command |
| `MS-TDS` | `2.2.6.9` | Zero-length `TM_PROPAGATE_XACT` cookie | An empty `US_VARBYTE` cookie unenlists the connection rather than enlisting it; keep the bytes and document the meaning |
| `MS-TDS` | `2.2.6.9` | `TM_ROLLBACK_XACT` names, savepoints and `fBeginXact` | A savepoint rollback answers `DONE` without `ENVCHANGE`; the latest remaining savepoint of a name matches in any case, wins over the exact transaction name and is used up; an unmatched name yields `6401`; contrary to the spec, `fBeginXact` on a savepoint rollback yields `3978` and ends the transaction |
| `MS-TDS` | `2.2.7.6` | Session state after `DONE_SRVERROR` | SqlClient treats `DONE_SRVERROR` as fatal except on its attention and reader-close drains; we fail the request like `DONE_ERROR` and every reader, those drains included, marks the connection known-dead, even after a non-fatal ERROR |
| `MS-TDS` | `2.2.7.7` | Token after a procedure call's `EXEC` `DONEINPROC` | SQL Server follows a prepared or parameterized batch's `EXEC` `DONEINPROC` (no count) with the wrapper's `RETURNSTATUS`/`RETURNVALUE` tail, not a `DONEPROC` or `DONEINPROC`; the RPC-tail look-ahead reads through a count-less, error-free one |
| `MS-TDS` | `2.2.7.9` | `ENVCHANGE` type 17 (`TransactionEnded`) payload layout | Require outer `Length = 11` and accept either `(0, 8)` or `(8, 0)` descriptor layout (validating inner lengths before reading), clearing `transaction_descriptor` to `0` either way |
| `MS-TDS` | `2.2.7.9` | Transaction `ENVCHANGE` emission under MARS (TM vs. batch-owned T-SQL) | Over MARS on SQL Server 2025, outer/full TM requests and T-SQL `COMMIT`/`ROLLBACK` ending a TM transaction emit `ENVCHANGE` `8`/`9`/`10`, whereas nested TM requests, plain savepoint rollbacks, and batch-owned T-SQL transactions emit no `ENVCHANGE` (rolling back unclosed batch-owned transactions with error `3997`); `TransactionState::apply_envchange` tracks only server-emitted connection-scoped `ENVCHANGE`s with per-subtype side matching and CAS verification |
| `MC-SMP` | `2.1` | SMP frames over TLS records and named-pipe messages | SQL Server parses each TLS record, and each message on its message-type named pipes, as whole SMP frames totalling at most one packet plus its SMP header, and drops the connection otherwise, so over TLS and named pipes each frame is written alone |
| `MC-SMP` | `3.1.3.1` / `3.1.5.2.3` | Receive window wider than the initial four packets | SQL Server 2017–2025 honor a client `WNDW` of up to 1024 packets, and each client ACK costs the server sending time; `SmpSessionCore` supports configurable base windows up to 64 packets, grows ×4 up to 1024 from a shared pool at ≥ 32 MiB/s with half-window ACKs, and keeps 4 packets / ACK every 2 for fixed spec-default windows |
| `MC-SMP` | `3.1.4.4` | `FIN` on a session whose request is still running | SQL Server kills the server session and fails the connection's next request with Msg 596, so a session whose request may still run is settled with `ATTENTION`, `EOM \| IGNORE`, or its framing tail instead, and the physical connection is retired without `FIN` when that cannot be done |
| `MC-SMP` | `3.3.2.2` | SID of a new session | SQL Server closes the connection on a `SYN` whose SID skips past one above the highest SID opened (closed lower SIDs may be reused), so SIDs are allocated in sequence and each `SYN` is queued under the allocation lock |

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

## MS-TDS 2.2.1.7 — The answer to a withdrawn message

**What the spec says / leaves open.** `[MS-TDS] 2.2.1.7` has a client end a partly sent message with
a packet carrying `IGNORE` and `EOM`, and the server then "returns a table response with a single
DONE token ... that has a status of DONE_ERROR". It does not single out a bulk load's data message
(`BulkLoad`, `0x07`), which the server starts loading before the message is complete.

**What really happens.** On SQL Server 2025:
- Outside a transaction (with TLS off and on):
  - A 16 MiB SQL batch withdrawn while it is still being sent is answered by a single `DONE` with
    `DONE_ERROR`, as the spec says.
  - A bulk load's data withdrawn after 20,000 rows is answered by an `INFO` token first (Msg 3621,
    class 0, "The statement has been terminated."), then by a `DONE` with `DONE_ERROR` and without
    `MORE`, `ATTN` or `SRVERROR`. No row of it is loaded.
- Measured on LocalDB `17.0.4025.3` (named pipes, plaintext after login):
  - For SQL batches outside a transaction across packet sizes `2,048–32,576` (up to 26 packets) and
    at packet size `8,000` (1–256 packets): withdrawing after ≤ 5 packets returns `DONE(0x0002,
    curcmd 0x0000, rowcount 0)`, and withdrawing after 6+ packets with `XACT_ABORT OFF` returns
    `DONE(0x0002, curcmd 0x00fd, rowcount 0)`. Outside a transaction at packet size `8,000`,
    withdrawing an `sp_executesql` RPC after 1 or 5 packets also returns plain `DONE(0x0002, curcmd
    0x0000, rowcount 0)` (4/4).
  - At packet size `8,000`, withdrawing a batch or `sp_executesql` RPC after ≤ 5 packets inside a
    committable Transaction Manager transaction returns `DONE(0x0002, curcmd 0x0000, rowcount 0)`
    and leaves the transaction open; withdrawing a 6+ packet batch with `XACT_ABORT OFF` returns
    `DONE(0x0002, curcmd 0x00fd, rowcount 0)` and leaves the transaction open.
  - At packet size `8,000` with 6+ packets, withdrawing an `sp_executesql` RPC or withdrawing a
    batch inside a committable TM transaction under `XACT_ABORT ON` emits additional tokens before
    `DONE(0x0002, curcmd 0x00fd, rowcount 0)`, never `DONEPROC`:
    - outside a transaction, a 6+ packet RPC returns `ERROR` 4002 (state 4, class 16) →
      `DONE(DONE_ERROR)` (30/30);
    - inside a committable TM transaction, a 6+ packet batch with `XACT_ABORT ON` returns
      `ENVCHANGE` 10 (RollbackTransaction) → `SESSIONSTATE` → `DONE(DONE_ERROR)` with no `ERROR`
      (20/20 rollbacks);
    - inside a committable TM transaction, a 6+ packet RPC with either `XACT_ABORT OFF` or `ON`
      returns `ERROR` 4002 → `ENVCHANGE` 10 (RollbackTransaction) → `SESSIONSTATE` →
      `DONE(DONE_ERROR)` (40/40 rollbacks; 60/60 combined across both transactional kinds).
  - Similarly, cancelling a running batch with `ATTENTION` inside a committable TM transaction at
    packet size `8,000` under `XACT_ABORT ON` emits `ENVCHANGE` 10 (RollbackTransaction) →
    `SESSIONSTATE` → `DONE(DONE_ERROR)` → `DONE(DONE_ATTN)` and rolls back the transaction (4/4),
    whereas under `XACT_ABORT OFF` the transaction survives.

**Resolution (what we do).** `NetworkTransport::drain_unparsed` (`UnparsedEnd::Withdrawal`) and
`answers_withdrawal` accept as the answer to an unparsed withdrawal only a `DONE` with `DONE_ERROR`
and without `MORE`, `ATTN` or `SRVERROR`, preceded by nothing but `INFO` tokens, at most 8 KiB in
all — matching the cases where no connection-wide state changed (`SmpSettlement::Withdrawal`
therefore keeps `skips_response() == false`). Any other withdrawal answer — including `ERROR`,
`ENVCHANGE` (such as rollback type 10), `SESSIONSTATE`, wrong `DONE` flags, or answers exceeding 8
KiB (whether crossed before or on the EOM packet) — fails settlement with `Error::ProtocolError`,
marks the transport dead, and retires the shared physical connection
(`SmpSession::retire_connection`), even if peer `FIN` accompanied the reply. An answer cut short by
peer `FIN` (or a peer `FIN` dispatched before settlement starts) fails settlement with
`Error::ConnectionClosed`, and a drain dropped after consuming part of an answer or after peer
`FIN` — or a session retried, closed, aborted, or dropped after peer `FIN` arrives while an
unvalidated withdrawal is still owed — retires the shared connection the same way: `drain_unparsed`
cannot reconcile connection-wide transaction or session-state changes, and leaving the multiplexer
alive would let sibling sessions reuse an invalidated transaction descriptor (SQL Server Msg 3971).
After any failed or dropped settlement (including peer `FIN` while a withdrawal packet still waits
for send credit), callers must re-read `smp_settlement()` (`Ended` reports `skips_response() ==
false` for a clean peer close, `Close` reports `skips_response() == true`, and `Unsettleable`
retires the shared connection on the next settle, close, abort, or drop). Unparsed `ATTENTION`
settlement (`SmpSettlement::Attention`) already reports `skips_response() == true`, so higher MARS
connection layers must reconcile or retire rather than reusing shared transaction state across an
unparsed settlement.

**Authoritative source.** Live SQL Server 2025:
- `mcr.microsoft.com/mssql/server:2025-latest` (TLS off and on): driver wire traces of a 16 MiB SQL
  batch withdrawn mid-send and a `BulkLoad` (`0x07`) data stream withdrawn after 20,000 rows (raw
  106-byte SQL Server response captured in `WITHDRAWN_BULK_LOAD_ANSWER` in
  `mssql-tds/src/connection/transport/network_transport/smp_tests.rs`).
- LocalDB `17.0.4025.3` (named pipes, plaintext after login): empirical probes of non-transactional
  batch withdrawals across packet sizes `2,048–32,576` (up to 26 packets), plus 1–256 packet batch
  and `sp_executesql` RPC withdrawals, transactional batch/RPC withdrawals, and `ATTENTION` under
  `XACT_ABORT OFF`/`ON` at packet size `8,000` (observing the 6-packet threshold, `ERROR` 4002,
  `ENVCHANGE` 10, `SESSIONSTATE`, and sibling Msg 3971 when the shared connection was left alive).

**Pinned by.** `mssql-tds/src/connection/transport/network_transport/smp_io.rs`
(`answers_withdrawal`, `drain_unparsed`, `retire_if_request_may_be_active`, `smp_settlement`) +
`mssql-tds/src/connection/transport/network_transport/smp_tests.rs`
(`a_smp_session_holding_part_of_a_message_is_withdrawn` with captured `WITHDRAWN_BULK_LOAD_ANSWER`
split across packets and synthetic token-sequence models of the observed rollback / `ERROR` 4002
replies, `withdrawn_smp_session_with_peer_fin_retires_shared_connection`,
`withdrawn_smp_session_dropped_wait_then_peer_fin_retires_on_followup`,
`withdrawn_smp_session_peer_fin_before_settle_retires_shared_connection`,
`withdrawn_smp_session_peer_fin_during_credit_wait_spares_siblings`, and
`an_oversized_withdrawal_answer_is_refused` before EOM, before EOM + `FIN`, and on EOM).

## MS-TDS 2.2.3.1.2 — Server replies before a multi-packet request's `EOM` packet

**What the spec says / leaves open.** `[MS-TDS] 2.2.3.1.2` defines `EOM` (`0x01`) as marking the
last packet of a message, while `2.2.1.7` distinguishes withdrawing an incomplete in-progress
message with `IGNORE | EOM` from cancelling a complete/running request with `ATTENTION`. The spec
does not state whether SQL Server can emit an early response packet while the client is still
transmitting a multi-packet request before `EOM`.

**What really happens.** On the sampled live server — SQL Server 2025 LocalDB (`17.0.4025.3`,
named pipe, TDS 7.4 plaintext) — `0/428` multi-packet requests and `0/17` further runs (`3`
sibling rollbacks, `12` `KILL`s, `2` batches over `65,536` packets) produced any reply packet
before `EOM`; `ATTENTION` on a complete/running request was answered `16/16` times in `~0.3 ms`.
(Behavior on other SQL Server versions or transports was not probed in this sample.)

**Resolution (what we do).** `NetworkTransport::open_session_settlement` treats any unread or
unframed inbound bytes while `smp_request.mid_message` is true as `SmpSettlement::Unsettleable`
rather than a normal withdrawal, because an early reply before `EOM` was never observed on the
sampled server and leaves session framing ambiguous. As a defensive guard in case a peer ever
emits an early reply before `EOM`, `NetworkTransport::send_smp_until` still exempts continuation
packets (`mid_message`) and `ATTENTION` from the empty-receive-queue check, and
`SmpSession::poll_recv_chunk_with_budget` tags `RecvChunk::pre_stamp` at dequeue time rather than
enqueue time so a defensive early reply read after the continuation commits is not misclassified
as stale.

**Authoritative source.** Live SQL Server 2025 LocalDB (`17.0.4025.3`, named pipe, TDS 7.4
plaintext): empirical multi-packet early-reply probe (`0/428` requests + `0/17` extra runs with
sibling rollbacks, `KILL`s, and >65,536-packet batches replied before `EOM`; `16/16` `ATTENTION`
acks in `~0.3 ms`).

**Pinned by.** `mssql-tds/src/connection/transport/network_transport/smp_io.rs`
(`open_session_settlement`, `send_smp_until`, `frame_previous_response`) +
`mssql-tds/src/connection/transport/network_transport/smp_tests.rs`
(`settle_smp_session_rejects_post_drain_ended_and_unframed_across_arms`,
`queued_response_data_refuses_neither_a_continuation_nor_an_attention`,
`pre_stamp_reset_phases_multi_packet_coalesced_and_early_continuation_reply`).

## MS-TDS 2.2.5.3.2 — MARS `ALL_HEADERS` `OutstandingRequestCount` and error 3981 / 3988 modeling

**What the spec says / leaves open.** `[MS-TDS] 2.2.5.3.2` defines `OutstandingRequestCount` as the
number of requests currently active on the connection, and says "The TransactionDescriptor MUST be
0, and OutstandingRequestCount MUST be 1 if the connection is operating in AutoCommit mode." It does
not say how the two combine under MARS, where several autocommit requests can be active at once, nor
which transaction manager requests (`2.2.6.9`) the server refuses while another MARS session still
has a pending result, or whether a refusal leaves the transaction active.

**What really happens.** `Microsoft.Data.SqlClient` 8.0.0 writes its count of open results: under
MARS, a second concurrent autocommit reader carries `2`, and a batch sent once both readers are
closed carries `1` again.

On SQL Server 2025 LocalDB (`17.0.4025.3`, collation `SQL_Latin1_General_CP1_CI_AS`),
`System.Data.SqlClient` 4.0.0.0 from Windows PowerShell 5.1 connected with
`Data Source=(localdb)\MSSQLLocalDB;Integrated Security=true;Database=tempdb;MultipleActiveResultSets=true;Packet Size=4096`.
Each case used a fresh connection. `BeginTransaction("t")` (or no name) began a transaction, and
`Save` or a `SAVE TRAN` batch set savepoints. A reader inside the transaction ran
`SELECT TOP (200000) a.object_id, a.name FROM sys.all_objects a CROSS JOIN sys.all_objects b`
and read one row (or none). Then, on the same connection:

- `Commit()`, `Save("sp2")` and `Rollback("sp")` to a savepoint failed with error `3981`
  (`class 16`) and ended the transaction: `@@TRANCOUNT` was 0 and SqlClient treated it as ended.
  The savepoint failed the same way when set by a `SAVE TRAN` batch, reused, named in another
  case, or named like the transaction.
- `Rollback()` and `Rollback("t")` succeeded.
- `Rollback("zz")`, and `Rollback("T")` for transaction `t`, failed with `6401` (`class 16`)
  and the transaction continued (`@@TRANCOUNT` 1).
- An outer `BeginTransaction()` failed with `3988` (`class 16`) and began nothing.

In every case the reader then returned all its remaining rows. SqlClient reports error numbers and
outcomes, not tokens.

The tokens came from a raw TDS 7.4 MARS client on the same server, over the instance's named pipe
with integrated authentication and no encryption. Session 1 ran a reader inside transaction `T1`,
which began with `TM_BEGIN_XACT` and had savepoint `sp`, and stopped reading after 4 frames, so
the server held unsent output. Session 0 then sent one request:

- `TM_COMMIT_XACT`, with or without `fBeginXact`, `TM_SAVE_XACT` (`sp2`) and `TM_ROLLBACK_XACT` to
  `sp`, with or without `fBeginXact`, answered `ERROR` 3981 (`class 16`, state 1 for `COMMIT`, 2
  for `SAVE`, 3 for the savepoint rollback, "The transaction operation cannot be performed because
  there are pending requests working on this transaction."), `ENVCHANGE` 10 (old value `T1`) and
  `DONE` with status `0x0002` and `CurCmd` 0xFD.
- A full `TM_ROLLBACK_XACT` answered `ENVCHANGE` 10 and `DONE`. With `fBeginXact`, it answered
  `ENVCHANGE` 10, `ERROR` 3988 (`class 16`, state 1) and `DONE` `0x0002`: the transaction rolled
  back and no new one began.
- An outer `TM_BEGIN_XACT` with descriptor 0 answered `ERROR` 3988 (state 1) and `DONE` `0x0002`
  with `CurCmd` 0xFD. A `TM_BEGIN_XACT` inside `T1` answered a bare `DONE` and `@@TRANCOUNT`
  became 2.
- After 3981 or a full rollback, the reader returned all its rows and ended with `ERROR` 3998
  (`class 16`, "Uncommittable transaction is detected at the end of the batch. The transaction is
  rolled back."), `ENVCHANGE` 10 and `DONE` `0x0002`. `@@TRANCOUNT` was 0 only once it finished.
  After an outer `BEGIN`'s 3988 it ended normally. The connection stayed open throughout.
- When session 1 instead ran `WAITFOR DELAY '00:00:02'; SELECT 7 AS v`, which had sent nothing yet,
  `COMMIT`, `SAVE`, a savepoint rollback and a full rollback were each answered after about 1.7
  seconds, when it finished, and ran normally.

**Resolution (what we do).** `mssql-mock-tds` records each request's `(TransactionDescriptor,
OutstandingRequestCount)` in `transaction_descriptor_headers` and checks that the header is present,
once, and 18 bytes long (`2.2.5.3`, `2.2.5.3.2`), without checking its values so a count above `1`
in autocommit is tolerated (callers that expect particular values assert them directly). Over SMP,
whenever another session still has a pending request or unsent output (including a held empty EOM
configured via `SmpMockConfig::empty_eom_after_response` / `empty_eom_delay`), the mock answers
`TM_COMMIT`, `TM_SAVE` and `TM_ROLLBACK` to a savepoint with the measured `3981` tokens and
forgets the transaction's names, refuses an outer `TM_BEGIN` with `3988`, answers a full
`TM_ROLLBACK` with `fBeginXact` with the rollback `ENVCHANGE` and `3988` and begins nothing, and
answers a full `TM_ROLLBACK` and an unmatched name as without pending work (`2.2.6.9`
`TM_ROLLBACK_XACT` entry below). Not
modelled: a request that has sent nothing yet, beside which the mock refuses instead of waiting;
a `TM_BEGIN` inside a transaction, answered as usual instead of with a bare `DONE`; and the
reader's `3998` ending, which a registered response doesn't include.

**Authoritative source.** `Microsoft.Data.SqlClient` 8.0.0 (`TdsParser.cs` `WriteMarsHeaderData`,
which writes `IncrementAndObtainOpenResultCount`), observed against `mssql-mock-tds`; the
`System.Data.SqlClient` measurement and the raw MARS measurement on SQL Server 2025 LocalDB
described above.

**Pinned by.** `mssql-mock-tds/src/protocol.rs` (`check_request_body`, `TransactionNames::decide`)
+ `transaction_names_resolve_rollbacks_as_sql_server_2025` (its "beside a pending request" rows
and 3981 states);
`mssql-mock-tds/src/smp/tests.rs` + `every_request_body_rule_is_checked` (its "batch,
OutstandingRequestCount 2" row),
`beside_unsent_output_only_a_full_rollback_succeeds`,
`begin_outside_a_transaction_while_another_request_has_unsent_output_fails_with_3988`.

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
`check_request_body`); `mssql-mock-tds/src/smp/tests.rs` + `every_request_body_rule_is_checked`
(its three "under TDS 7.3" rows) and `every_reset_carrying_request_is_acknowledged_first`;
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
`string_column_metadata_carries_the_sql_latin1_collation`.

## MS-TDS 2.2.5.5.1.6 — Padded `DECIMALN` and `NUMERICN` values

**What the spec says / leaves open.** `[MS-TDS] 2.2.5.5.1.6` specifies a sign byte and
4, 8, 12 or 16 magnitude bytes. It calls the width for a precision the maximum and allows a
smaller width. Read literally, that rules out 12 magnitude bytes for precision 10.

**What really happens.** SQL Server returned `1.23` for both `0x6A` and `0x6C` at all four
widths, including a 13-byte `decimal(10,2)` value with sign. This held for precisions 5, 10,
19, 20, 28, 29 and 38 at scale 2 in RPC parameters, TVP cells, BulkLoad rows and `sql_variant`.
At precisions 5, 10 and 38, for both signs and every width that could hold the boundary,
unscaled `10^p - 1` succeeded and `10^p` failed (8023 for RPC and `sql_variant`, 8043 for
TVP, 9803 for BulkLoad). Even 9 bytes can hold an invalid `decimal(10,2)`. A declared maximum
below the precision's width was accepted in RPC, TVP and BulkLoad for every value width it
could hold: 5 at precisions 10, 19, 20, 25, 28, 29 and 38; 9 at 20, 28, 29 and 38; 13 at 29
and 38, so each narrower maximum at both edges of every wider precision band. A value longer
than its declared maximum failed in RPC (8016) and TVP (8037) but was stored by BulkLoad, which
also stored over-long values of the other length-prefixed types tried.

**Resolution (what we do).** The mock checks the full little-endian magnitude independently
of width. It accepts any declared maximum of 5, 9, 13 or 17 with precision 1 to 38 and
rejects a longer value in every container, including BulkLoad; `sql_variant` carries only
precision and scale for these base types (`2.2.5.5.4`). A range violation is `Protocol`, not
a simulated server diagnostic. A valid TVP or `sql_variant` remains `UnsupportedByMock` after
validation.

The mock is stricter than SQL Server in two ways, as mock policy, since the spec allows neither.
SQL Server returned `1.23` for value widths 6, 8, 10 and 16 (not a sign byte plus 4, 8, 12 or 16
bytes) and for sign byte 2 at width 9, for both type IDs at precision 10 in all four containers
(declared maximum 17; `sql_variant` outer maximum 8,016). The mock rejects both.

**Authoritative source.** Raw TDS 7.4 probes against SQL Server 2025 LocalDB 17.0.4025.3 only,
over the instance's named pipe with integrated authentication and no encryption, a fresh
connection per case. RPC and `sql_variant`: `sp_executesql` (ProcID 10) running
`SELECT CONVERT(nvarchar(60),@p) AS answer` with `@p decimal(p,2)` or `@p sql_variant`. TVP:
`SELECT CONVERT(nvarchar(60),v) AS answer FROM @p` over a table type `(v decimal(p,2) NULL)`,
dropped afterwards. BulkLoad: `INSERT BULK #wt ([v] decimal(p,2))` into
`#wt(v decimal(p,2) NULL)`, read back with `SELECT CONVERT(nvarchar(60),v) AS answer FROM #wt`.
Declared maximums 17, and 5, 9 or 13 where narrower or exceeded, for direct values and columns;
outer maximum 8,009 for `sql_variant`.

**Pinned by.** `mssql-mock-tds/src/prepared.rs` + `decimal_padding_is_independent_of_precision`,
`decimal_unscaled_magnitude_must_fit_precision`; `mssql-mock-tds/src/smp/tests.rs` +
`bulk_load_validates_token_stream_and_rejects_malformed_payloads`.

## MS-TDS 2.2.5.5.1.8 — Date and time value ranges

**What the spec says / leaves open.** `[MS-TDS] 2.2.5.5.1.8` gives each date and time type's
encoding: days since January 1, year 1 for `date`, a count of 10^-n-second increments "since 12
AM within a day" for `time(n)`, days since January 1, 1900 with 300 counts per second for
`datetime` ("Negative numbers are allowed to represent dates since January 1, 1753"), and a time
zone offset that "MUST be between -840 and 840" for `datetimeoffset`. It gives no upper date
bound, and doesn't say whether the offset's range is all a `datetimeoffset` must satisfy.

**What really happens.** SQL Server 2025 LocalDB 17.0.4025.3 accepted these values and rejected
the next ones, in RPC parameters (8023), TVP cells (8043), BulkLoad rows (7339) and `sql_variant`
(8023):

- `date`: day 3,652,058 (9999-12-31); 3,652,059 and 0xFFFFFF failed.
- `time(n)`: 86,400 × 10^n − 1 at scales 0 and 7; one day failed at scales 0, 3 and 7.
- `datetime2(7)`: 9999-12-31 23:59:59.9999999; one day of time, or day 3,652,059, failed.
- `datetimeoffset(7)`: 9999-12-31 23:59:59.9999999 UTC at offset 0. The same time at +840, and
  0001-01-01 00:00 UTC at -840, failed: the local time must stay in range too. One day of time,
  or day 3,652,059, failed at offset 0.
- `datetime`: days -53,690 (1753-01-01) to 2,958,463 (9999-12-31), with 25,919,999 counts;
  day -53,691, day 2,958,464 and 25,920,000 counts failed.
- `smalldatetime`: day 65,535 (2079-06-06) at minute 1,439; minute 1,440 failed.

A fixed-length `DATETIME` (0x3D), `DATETIM4` (0x3A) or `INT4` (0x38) RPC parameter failed with
8009, even with an in-range value.

**Resolution (what we do).** The mock checks each of these ranges in every container, including
the local time of a `datetimeoffset`, and rejects a value outside them as `Protocol`. It still
accepts fixed-length types as RPC parameters.

**Authoritative source.** Raw TDS 7.4 probes against SQL Server 2025 LocalDB 17.0.4025.3, set up
as for `2.2.5.5.1.6` above with the date or time type in place of `decimal(p,2)`: `datetime` and
`smalldatetime` as `DATETIMN` 8 and 4 in RPC, TVP and BulkLoad, and as base types 0x3D and 0x3A in
`sql_variant`, outer maximum 8,009.

**Pinned by.** `mssql-mock-tds/src/prepared.rs` (`Temporal::valid`) +
`date_and_time_values_must_be_in_range`.

## MS-TDS 2.2.6.4 — `LOGIN7` length limit

**What the spec says / leaves open.** `[MS-TDS] 2.2.6.4` says a `LOGIN7` "MUST NOT be longer
than 128K-1 bytes". It names no lower limit. `[MS-TDS] 3.3.5.5` has the server close the
connection without a response when a `LOGIN7` isn't structurally valid, but doesn't say whether
an over-long one counts.

**What really happens.** An integrated-authentication `LOGIN7` padded with unreferenced zero bytes
after its data got `LOGINACK` at 48,353 bytes. At 48,354 bytes or more, SQL Server closed the
connection without a token, whether it was sent in 1,024-byte or 4,096-byte packets. At 131,071
bytes and above, the pipe broke after about 57 KB had been written. The cause of the lower
threshold is unknown.

**Resolution (what we do).** The mock closes the connection once the reassembled `LOGIN7` exceeds
131,071 bytes, checking each packet as it is buffered, so it never answers a message the spec
forbids or buffers one without bound. It enforces only the spec's limit, not the unexplained lower
threshold, and accepts lengths from 48,354 to 131,071 bytes that SQL Server closed. Apart from
`PRELOGIN`, which its `u16` offsets bound to 131,070 bytes, it caps no other message: the spec
gives `FEDAUTH_TOKEN` and requests no length limit, SQL Server's documented batch limit is
65,536 × the network packet size, and LocalDB ran a 2,097,188-byte batch and an RPC carrying an
8,388,608-byte `nvarchar(max)` value.

**Authoritative source.** Raw TDS 7.4 probes over named pipes against SQL Server 2025 LocalDB
17.0.4025.3 only, a fresh connection per length; through `System.Data.SqlClient` with 4,096-byte
packets against the same instance, the batch `SELECT 1 AS a /*`, 131,072 or 1,048,576 `x`
characters and `*/`, and `SELECT DATALENGTH(@p)` with an `nvarchar(max)` `@p` of 131,072 or
4,194,304 characters;
[maximum capacity specifications](https://learn.microsoft.com/en-us/sql/sql-server/maximum-capacity-specifications-for-sql-server).

**Pinned by.** `mssql-mock-tds/src/server.rs` + `multi_packet_login7_is_capped_at_128k_minus_one`,
`batches_and_rpcs_longer_than_the_login7_cap_are_answered`.

## MS-TDS 2.2.6.6 — `sp_prepare` column descriptions and `sp_prepexec` handles

**What the spec says / leaves open.** `[MS-TDS] 2.2.6.6` assigns `sp_prepare` ProcID 11.
The [procedure contract](https://learn.microsoft.com/en-us/sql/relational-databases/system-stored-procedures/sp-prepare-transact-sql)
lists `0x0001` (`RETURN_METADATA`) for the optional fourth argument, but does not say what
omitting it returns or whether an explicit `DEFAULT` is equivalent. Neither source says what a
by-value handle returns for `sp_prepare` or `sp_prepexec` (ProcID 13), nor which name the
output handle carries.

**What really happens.** On fresh connections, `SELECT 1 AS a, N'x' AS b` gave identical
responses for omission and `int` 1: `COLMETADATA`, `DONEINPROC` (`MORE | COUNT`, zero rows,
`CurCmd` 0xC1), `RETURNSTATUS` 0, `RETURNVALUE` and `DONEPROC` (0xE0). The output parameter
echoed its request name (including empty), ordinal 0, flags 0, `INTN` width 4. Passing `int`
0, 2 or 3, `NULL`, `nvarchar` N'1', or 1 as `tinyint`, `smallint` or `bigint` yielded error
214 (state 3, class 16), `RETURNSTATUS` 214, a NULL `RETURNVALUE` and `DONEPROC` with
`DONE_ERROR`. `fDefaultValue` did not change the outcome for encoded NULL, 0, 1 or 2:
the usual `DEFAULT` with NULL payload failed, but an encoded `int` 1 succeeded.
Passing the handle by value yielded only error 591 (state 52, class 16) and `DONEPROC`
with `DONE_ERROR`, even with an invalid option.

`sp_prepare` also freed a live `int` handle passed as OUTPUT (by ProcID 11 or by name) whenever
at least three arguments were supplied — on success, on invalid `@options = 0` (`214`), and on a
failing SQL statement (`208`) — so a subsequent `sp_execute` got `8179`. With fewer than three
arguments (`201`), a by-value handle (`591`), or a trailing `NoExecFlag` (`0xFE`), the handle
stayed live. `NoExecFlag` returned error `590` (state 1, class 16, `"RPC was aborted without
execution."`) and `DONEPROC` (`DONE_ERROR`) on `sp_executesql`, `sp_prepare`, `sp_execute` (with a
handle or by name), `sp_prepexec`, and `sp_unprepare` (both by ProcID and by name) as well as named
procedures (`sp_who`, `sys.sp_help`, and a nonexistent `dbo.NoSuchProc_1139`); only 0-argument
`sp_execute` by ProcID 12 returned error `4002` (state 2, class 16) + `DONE` (`DONE_ERROR`,
`CurCmd` `0xFD`). `sp_unprepare` with a second argument returned error `8144` (state 5) and kept the
handle live. When `@handle` carried `fDefaultValue` (`0x02`/`0x03`) alongside an encoded live
handle, SQL Server still used that value on `sp_prepare`, `sp_prepexec`, `sp_execute`, and
`sp_unprepare`.

`sp_prepexec` passed a by-value handle (NULL or 5, by ProcID or name) yielded only error 591
(state 53, class 16) and `DONEPROC` with `DONE_ERROR`: no `RETURNSTATUS`, and nothing ran.
A live handle passed by value stayed usable. Passed as OUTPUT, a live handle was released
(`sp_execute` then gave 8179) and replaced. The `RETURNVALUE` echoed the request's name (empty,
`@handle` or `@h`) with flags 0, and the rows closed with `DONEINPROC` 0x0011 (`MORE | COUNT`).
The 591 `ProcName` was empty for a ProcID call and `sp_prepexec` for a call by name.

**Resolution (what we do).** After wire validation, the mock models those completions without
executing the query. Only success allocates a handle. Both `sp_prepare` and `sp_prepexec` free a
live OUTPUT handle whenever `>= 3` arguments are present and `NoExecFlag` is absent (including on
`214` and `208`), and keep it on `< 3` arguments, by-value `591`, and `NoExecFlag` (`590` state 1).
`NoExecFlag` answers `590` (state 1) on every validated RPC (including 0-argument ProcID 12
`sp_execute`, where SQL Server returned `4002`). `sp_unprepare` frees a handle only when
`count == 1` (leaving extra-argument calls as lookup-miss `DONE` with the handle intact rather than
`8144`). The mock still honors `fDefaultValue` on `@handle` and `@stmt` by discarding the encoded
payload (`default_value_flag_discards_handle_and_statement_payloads`), whereas SQL Server ignores
the flag and uses the encoded value. It uses the registered shape, not SQL analysis: the example
above uses the mock's nullable `INTN` and `nvarchar(4000)` rather than the server's computed `INT4`
and `nvarchar(1)`. Zero columns or multiple registered sets omit metadata. Multiple registered sets
return `RETURNSTATUS` 8182, as two `SELECT`s did. A second statement without its own registered
result cannot be detected.

Otherwise the mock returns `RETURNSTATUS` 0 on success. It doesn't return the observed 8182 for
`SET`/`DECLARE` followed by a `SELECT` (registered as one rowset), nor the last error (e.g. 214)
repeated on a reused connection. It omits statement-specific `DONEINPROC` for zero-column registrations
(`SET NOCOUNT ON`: 0x01/0xB9; `DECLARE @i int = 1`: 0x11/0xC1). It leaves missing required
arguments or an unregistered statement as a lookup miss, not a SQL compiler or arity check
(the server returned 201 for fewer than three arguments). The mock's ERROR server name is empty.

For `sp_prepexec`, the mock refuses a by-value handle with the measured 591 before releasing,
preparing or running anything, and echoes the request's name with flags 0 for both procedures.
It leaves the ERROR `ProcName` empty for calls by name, returns a lone `DONE` rather than 8179 for
`sp_execute` of a released handle, and omits `DONE_COUNT` from every result set's `DONE` or `DONEINPROC`.

**Authoritative source.** SQL Server 2025 LocalDB 17.0.4025.3 only. Raw TDS 7.4 captures over the
instance's named pipe, with integrated authentication and no encryption: ProcID 11 and named
`sp_prepare` with NULL and live output/by-value `int` handles (including `@options` 0/1/2/3/NULL,
failing SQL `208`, `< 3` arguments, and `fDefaultValue`), plus `System.Data.SqlClient`
stored-procedure calls checking field and row counts, output values and diagnostics; ProcID 13 and
named `sp_prepexec` with NULL, 5 and live handles (by value and as OUTPUT, named empty, `@handle`
and `@h`, `< 3` arguments, and `fDefaultValue`); ProcID 12 `sp_execute` and ProcID 15 `sp_unprepare`
(1- and 2-argument and `fDefaultValue`); and trailing `NoExecFlag` (`0xFE`) on ProcIDs 10, 11, 12,
13, 15, their named equivalents, `sp_who`, `sys.sp_help`, and `dbo.NoSuchProc_1139`.

**Pinned by.** `mssql-mock-tds/src/prepared.rs` +
`sp_prepare_returns_columns_without_rows_for_omitted_or_one`,
`sp_prepare_describes_both_registered_columns_without_rows`,
`sp_prepare_echoes_output_name_on_success_and_null_handle_on_error`,
`sp_prepare_rejects_by_value_before_lookup_or_handle_allocation`,
`sp_prepare_skips_metadata_for_empty_or_multiple_result_sets`,
`sp_prepare_invalid_options_return_214_after_validation_without_mutating_handles`,
`sp_prepare_allocates_handle_without_rows_and_round_trips_with_execute_and_unprepare`,
`prepexec_echoes_output_handle_and_refuses_by_value`,
`prepexec_releases_piggybacked_input_handle`,
`default_value_flag_discards_handle_and_statement_payloads`.

## MS-TDS 2.2.6.6 — RPC parameter name length

**What the spec says / leaves open.** Each `ParameterData` starts with the
parameter name as a `B_VARCHAR`, whose one-byte count is in UTF-16 code units
(2.2.5.2.2). The section gives no name limit below the 255 that one byte can
hold, and doesn't say that the counts `0xFE` and `0xFF` collide with
`NoExecFlag` and `BatchFlag`, which can appear at the same position between
RPCs in a batch.

**What really happens.** SQL Server 2019 LocalDB (15.0.4382.1) accepted a
128-unit name (`@` followed by 127 × `名`, 382 UTF-8 bytes). A 129-unit name
failed with error 8005, "Parameter 1: The parameter name is invalid".

**Resolution (what we do).** Count the name in UTF-16 code units and reject
names over 128 units before any byte of the RPC is written. This also keeps
the reserved `0xFE`/`0xFF` counts off the wire.

**Authoritative source.** Live LocalDB stored-procedure calls through
`execute_stored_procedure` with 128- and 129-unit names.

**Pinned by.** `named_parameter_name_count_is_utf16_units`,
`named_parameter_name_bound_is_128_utf16_units`,
`an_overlong_name_on_a_later_named_parameter_sends_nothing`,
`test_stored_proc_non_ascii_parameter_names`, and
`test_stored_proc_parameter_name_length_bound` in `mssql-tds`.

## MS-TDS 2.2.6.9 — Transaction manager names

**What the spec says / leaves open.** The transaction and savepoint name fields
are `B_VARBYTE` (one-byte length in bytes), but the section does not specify the
encoding or identifier limit.

**What really happens.** Using `System.Data.SqlClient`, SQL Server 2019 LocalDB
(15.0.4382.1) accepted 32 UTF-16 code units for named begin and save requests,
including 16 supplementary characters. At 33 units, named begin, save, and
rollback returned error 103, including for 17 Unicode scalar values (16
supplementary characters followed by one BMP character). Separately, the
`Microsoft.Data.SqlClient` request writer encodes the UTF-16LE byte count with
an unchecked byte cast, which can wrap at 128 code units or more. Its commit
request sends no name.

The driver integration tests also verified supplementary-character restart
names for both commit-and-begin and rollback-and-begin on LocalDB.

**Resolution (what we do).** Encode names with their UTF-16 byte count.
Reject names over 32 units before starting a command or writing a request
instead of relying on server rejection. The same limit for a named commit or
the new name in commit/rollback-and-begin is driver policy; the probes did not
establish the upper bound for those server paths. Reject an explicit empty rollback name rather
than encoding it as an unnamed full rollback.

**Authoritative source.** Live LocalDB using `System.Data.SqlClient` named
`BeginTransaction`, `Save`, and `Rollback` APIs;
[`Microsoft.Data.SqlClient` `TdsParser.TdsExecuteTransactionManagerRequest`](https://github.com/dotnet/SqlClient/blob/main/src/Microsoft.Data.SqlClient/src/Microsoft/Data/SqlClient/Parser/TdsParser.cs)
for request framing and [`SqlInternalTransaction.Rollback(string)`](https://github.com/dotnet/SqlClient/blob/main/src/Microsoft.Data.SqlClient/src/Microsoft/Data/SqlClient/SqlInternalTransaction.cs)
for empty-name rejection.

**Pinned by.** `transaction_names_use_utf16_byte_lengths`,
`transaction_name_utf16_limit`, `rollback_distinguishes_empty_from_absent_name`,
`rejected_transaction_names_leave_connection_usable`, `test_req_savepoint`,
`test_req_commit_new_transaction_named`, and `test_req_rollback_new_transaction_named`
in `mssql-tds`.

## MS-TDS 2.2.6.9 — Zero-length `TM_PROPAGATE_XACT` cookie

**What the spec says / leaves open.** The `TM_PROPAGATE_XACT` payload is a
`US_VARBYTE` described only as an opaque buffer the server uses to enlist in a
DTC transaction. The section does not say what a zero-length buffer means.

**What really happens.** Reference drivers send a zero-length payload to
unenlist: `System.Data.SqlClient` `SqlInternalConnection.EnlistNull` calls
`PropagateTransactionCookie(null)`, and `Microsoft.Data.SqlClient` writes a
`null` cookie as a zero `USHORT` length with no bytes. This rests on
reference-driver source, not a live SQL Server wire capture.

**Resolution (what we do).** Encode an empty cookie as a zero length with no
bytes, and document on the public variant that it unenlists rather than
enlists.

**Authoritative source.**
[`SqlInternalConnection.cs:559-578`](https://github.com/microsoft/referencesource/blob/3b1eaf5203992df69de44c783a3eda37d3d4cd10/System.Data/System/Data/SqlClient/SqlInternalConnection.cs#L559-L578)
(`EnlistNull`) and
[`TdsParser.cs:10077-10086`](https://github.com/dotnet/SqlClient/blob/8efcac7868a8820cfca06e34ab2cfd8eb815e8bc/src/Microsoft.Data.SqlClient/src/Microsoft/Data/SqlClient/Parser/TdsParser.cs#L10077-L10086)
(the `Propagate` request writer).

**Pinned by.** `propagate_writes_cookie_as_us_varbyte` in `mssql-tds`.

## MS-TDS 2.2.6.9 — `TM_ROLLBACK_XACT` names, savepoints and `fBeginXact`

**What the spec says / leaves open.** `[MS-TDS] 2.2.6.9` says "If XACT_NAME is nonempty, this
request rolls back the named transaction. This implies that if XACT_NAME specifies a savepoint
name, the rollback only goes back until the specified savepoint", and "If fBeginXact is 1, and the
ROLLBACK only rolled back to a savepoint, the Begin_Xact operation is ignored and trancount remains
unchanged." It doesn't say what a rollback to a savepoint returns, how names match (case, a reused
name, a savepoint named like the transaction), or what a name matching nothing returns.

**What really happens.** On SQL Server 2025 LocalDB (`17.0.4025.3`, collation
`SQL_Latin1_General_CP1_CI_AS`), a raw TDS 7.4 client sent `TransactionManager` messages over the
instance's named pipe, with integrated authentication, no encryption and no MARS. Each message
carried the descriptor from the last `ENVCHANGE` 8 in its 18-byte Transaction Descriptor header
and UTF-16LE names. Every `DONE` below has `CurCmd` 0xFD.

- `TM_SAVE_XACT` `sp` answered `DONE`. `TM_ROLLBACK_XACT` `sp` answered `DONE` alone, without
  `ENVCHANGE`, and the transaction continued (`@@TRANCOUNT` 1).
- A rollback by empty name, or by the transaction's name, answered `ENVCHANGE` 10 and `DONE`.
- Savepoint names matched in any case (`SAVE sp`, `ROLLBACK SP`). The transaction's name matched
  exactly: after `BEGIN t`, `ROLLBACK T` failed with `6401`. In a T-SQL batch on the same instance
  (`master`, case-insensitive), `ROLLBACK TRAN outer1` after `BEGIN TRAN Outer1` also failed with
  `6401` and the transaction continued. In a database created with `Latin1_General_CS_AS`, a
  `SAVE TRAN sp` batch followed by `ROLLBACK TRAN SP` failed with `6401`, the transaction continued
  (`@@TRANCOUNT` 1), and `ROLLBACK TRAN sp` then succeeded: savepoint names follow the current
  database's collation, transaction names are always case-sensitive.
- A savepoint rollback used up the savepoint it reached: `SAVE sp`, `ROLLBACK sp`, `ROLLBACK sp`
  answered `DONE`, then `6401`, and the transaction continued. A `SAVE TRAN sp` and two
  `ROLLBACK TRAN sp` batches did the same. With a reused name, each rollback reached the latest
  remaining savepoint (`SAVE sp` twice, then `ROLLBACK sp` three times: `DONE`, `DONE`, `6401`).
  Savepoints before it survived (`SAVE sp`, `SAVE b`, `SAVE sp`, `ROLLBACK sp`, `ROLLBACK b`,
  `ROLLBACK sp`: all `DONE`); later ones were discarded (`SAVE a`, `SAVE b`, `ROLLBACK a`, then
  `ROLLBACK b` failed with `6401`).
- A savepoint named like the transaction won until used up: `BEGIN t`, `SAVE t`, `ROLLBACK t`
  answered `DONE`; a second `ROLLBACK t` answered `ENVCHANGE` 10 and `DONE` and ended the
  transaction (`@@TRANCOUNT` 0).
- A savepoint set by a `SAVE TRAN sp` batch was found.
- A name matching nothing answered `ERROR` 6401 (`class 16`, "Cannot roll back zz. No transaction
  or savepoint of that name was found.") and `DONE` with `DONE_ERROR`; the transaction continued.
- `COMMIT` or a full rollback forgot the savepoints and the transaction's name: with `fBeginXact`,
  the next transaction took the `BEGIN_XACT_NAME` (none when it was empty), and rolling back to an
  old savepoint or name failed with `6401`.
- Contrary to the spec, a rollback to a savepoint with `fBeginXact` answered `ERROR` 3978
  (`class 16`, "Beginning a new transaction after rollback to save point is not allowed."),
  `ENVCHANGE` 10 and `DONE` with `DONE_ERROR`, and ended the transaction (`@@TRANCOUNT` 0).
  `fBeginXact` on an unmatched name still answered `6401`.
- Outside a transaction, every rollback failed with `3903`, `COMMIT` with `3902` and `TM_SAVE_XACT`
  with `628`.

**Resolution (what we do).** On both the SMP and non-SMP paths, the mock keeps the names that
`TM_BEGIN_XACT`, `TM_SAVE_XACT` and `fBeginXact` set on the connection and answers rollbacks as
measured above. It lowercases savepoint names for the case-insensitive match. It forgets the names
when a transaction ends, including by `3981` or `3978`. Not modelled: names over 32 UTF-16 code
units (error 103, see the `2.2.6.9` names entry above); names set by `SAVE TRAN` or
`BEGIN TRAN` text, which the mock doesn't run, so a rollback to one fails with `6401`; a
`TM_BEGIN_XACT` inside a transaction, which resets the names; the old value of the `ENVCHANGE`
ending a transaction that `fBeginXact` began (SQL Server sends that transaction's descriptor; the
mock always sends `1`); case-sensitive collations; `RESETCONNECTION`; and requests outside a
transaction, which are answered as inside one. Every
`DONE` it sends for a transaction manager request it reads, success or error, carries `CurCmd`
0xFD as measured, including with `3981` and `3988` (`2.2.5.3.2` above). A request withdrawn by
`EOM | IGNORE`, or rejected for its Trace Activity header before it is read (`2.2.5.3.3` above),
gets the mock's generic `DONE` with 0xC1. Errors `6401`, `3978`, and `3988` carry state 1; `3902`
carries state 3 (including beside an unread MARS reader with no active transaction, where SQL
Server answered `3902` rather than `3981`, matching the mock's `TM_COMMIT_ERROR_KEY` priority).

**Authoritative source.** The raw TDS 7.4 measurement on SQL Server 2025 LocalDB described above.

**Pinned by.** `mssql-mock-tds/src/protocol.rs` (`TransactionNames::decide`,
`answer_transaction_manager_request`) + `transaction_names_resolve_rollbacks_as_sql_server_2025`,
`transaction_manager_keys_shape_only_the_requests_they_name`;
`mssql-mock-tds/src/server.rs` + `rollback_to_a_savepoint_keeps_the_transaction_without_mars`,
`malformed_transaction_manager_payload_closes_without_mars`;
`mssql-mock-tds/src/smp/tests.rs` + `beside_unsent_output_only_a_full_rollback_succeeds`,
`malformed_transaction_manager_payloads_record_violation_and_close` (its "TM_ROLLBACK_XACT with
name + fBeginXact=0" row); live by `mssql-rs/tests/transactions.rs` +
`live_transaction_name_matches_only_in_its_exact_case`,
`live_savepoint_names_follow_a_case_sensitive_database_collation`.

## MS-TDS 2.2.7.6 — Session state after `DONE_SRVERROR`

**What the spec says / leaves open.** `DONE_SRVERROR` (0x100) is "used in place of DONE_ERROR when
an error occurred on the current SQL statement, which is severe enough to require the result set,
if any, to be discarded." The section does not say whether the session survives, nor that the flag
can arrive after a non-fatal ERROR token or with no ERROR token at all.

**What really happens.** `Microsoft.Data.SqlClient` adds a `FATAL_ERROR_CLASS` (20) error for a
`DONE_SRVERROR`, whether or not ERROR tokens preceded it, with the note "the server will always break
the connection in this case". It skips that branch on `RunBehavior.Clean` runs (`Clean` = 5, which
`Attention` = 13 also contains): the attention settlement in `ProcessAttention` and the reader-close
drain in `DrainData`. Live on SQL Server 2025 (17.x), a sysadmin's `RAISERROR('...', 20, 1) WITH LOG`
returns ERROR 50000 (class 20), ERROR 2745 (class 16), ERROR 596 (class 21), then
`DONE(ERROR | SRVERROR)`, and the server closes the session; class 18 returns only `DONE(ERROR)`.
Under MARS on SQL Server 2025 LocalDB (`17.0.4025.3`, named pipes, plaintext after login), the same
`RAISERROR` on one `[MC-SMP]` session ends with `DONE(ERROR | SRVERROR)` and `SMUX_FIN` and kills
the entire physical connection (<1 ms if siblings are idle, ~2 s if a sibling is blocked mid-result,
during which requests sent on a sibling silently never execute). No
reproducible statement sent the flag without ERROR tokens, so that case is pinned with injected tokens.
msodbcsql reads a different signal: its `OnMessage` in `sqlctokn.cpp` marks the connection dead for an ERROR
token of class `MINFATALERR` (20) or higher, and `DONE_SRVERROR` only fails the statement. This comes from
a review of that source, which was not checked here. Because the server sent the flag only with a class-20+
ERROR, the two signals agree in the cases observed.

**Resolution (what we do).** `DoneToken::has_error()` treats `DONE_SRVERROR` as a failure like
`DONE_ERROR`, and every token reader calls `mark_connection_broken()` on a DONE, DONEPROC or
DONEINPROC carrying it (and on a class-20+ `ERROR` token), so a broken session is never returned to
a pool and, on `[MC-SMP]`, the shared physical connection is retired immediately so sibling sessions
cannot keep sending onto a doomed pipe. Unparsed `[MC-SMP]` settlement and teardown also inspect
every guaranteed `DONE` boundary — complete unread responses (`Discard`, `Close` after `FinReceived`,
`Drop`/`close`/`abort`), unapplied `attention_settlement` tokens, and `AttentionAck` EOM tails
(including unread non-EOM packet tails) — and retire the shared connection immediately on
`DONE_SRVERROR` or a retained class-20+ `ERROR`. This deliberately goes
further than SqlClient on its attention and drain paths: those paths also retire, because the
server is documented to break the session whichever path reads the flag. The cost is that a
cancelled request whose settlement carries `DONE_SRVERROR` is not treated as settled, so session
recovery is disarmed for that connection where SqlClient would keep it.

**Authoritative source.**
[`Microsoft.Data.SqlClient` `TdsParser.TryProcessDone`](https://github.com/dotnet/SqlClient/blob/main/src/Microsoft.Data.SqlClient/src/Microsoft/Data/SqlClient/Parser/TdsParser.cs)
(the `DONE_SRVERROR` branch); live SQL Server 2025 LocalDB (`17.0.4025.3`) MARS `RAISERROR(..., 20, 1) WITH LOG` probes.

**Pinned by.** `done_token_has_error_reads_both_error_flags` (`mssql-tds/src/token/tokens.rs`),
`a_server_error_done_retires_the_connection_on_every_read_path`
(`mssql-tds/src/connection/tds_client/tests/response_state.rs`),
`a_server_error_done_ending_a_row_set_retires_the_connection` and
`completing_a_failed_row_set_accepts_an_error_flagged_done_proc`
(`mssql-tds/src/connection/tds_client/tests/statement_errors.rs`),
`settle_smp_session_retires_on_attention_ack_with_server_error`,
`smp_parsed_attention_drain_retires_connection_on_fatal_error`,
`smp_parsed_attention_drain_retires_before_next_await_on_fatal_prefix`,
`smp_discard_and_drop_retire_connection_on_unread_fatal_error`, and
`tds_client_fatal_error_and_server_error_done_retire_shared_smp_connection`
(`mssql-tds/src/connection/transport/network_transport/smp_tests.rs`),
`unframed_scanner_reassembles_split_header_and_multi_chunk_packets`,
`unframed_scanner_ignores_flag_like_tail_on_non_final_packet`,
`unframed_scanner_finds_flag_in_second_message_and_resets_tail_at_eom`, and
`unframed_scanner_rejects_short_and_empty_non_eom_headers`
(`mssql-tds/src/connection/transport/network_transport/smp_io.rs`), and live by
`test_server_error_done_fails_and_retires_the_connection`
(`mssql-tds/tests/test_client_read_apis.rs`).

## MS-TDS 2.2.7.7 — Token after a procedure call's `EXEC` `DONEINPROC`

**What the spec says / leaves open.** `[MS-TDS] 2.2.7.7` states that "a DONEINPROC token MUST be
followed by another DONEPROC token or a DONEINPROC token". It does not cover a procedure called
from inside an RPC (`sp_prepexec`, `sp_executesql`), where the wrapper's own return tokens come
after the inner statements.

**What really happens.** LocalDB 17.0.5075.4, with a procedure
`#p @i int, @o int OUTPUT AS SET NOCOUNT ON; SELECT 7 AS a; SET @o = @i + 1; RETURN 3` prepared as
`{? = call #p(?, ?)}`, `{call #p(?, ?)}` and `EXEC #p ?, ? OUTPUT` and run with `SQLExecute`. The
response bytes were decoded independently from the driver's packet hex dumps. All three shapes send
the same order:

```text
COLMETADATA  ROW
DONEINPROC(MORE|COUNT, CurCmd=0xC1 SELECT, 1)
DONEINPROC(MORE, CurCmd=0xE0 EXECUTE, 0)      <- the EXEC statement, no COUNT
RETURNSTATUS(0)                               <- sp_prepexec's status, not DONEPROC
RETURNVALUE(handle)  [RETURNVALUE(@ret = 3)]  RETURNVALUE(@o = 6)
DONEPROC(FINAL, CurCmd=0xE0, 0)
```

So a `DONEINPROC` is followed by `RETURNSTATUS`. msodbcsql 18.07.0001 reads through that
count-less `DONEINPROC` and delivers the outputs on the fetch that ends the row set. When the
procedure ends with a counted statement (a `SET @v = ...` under `NOCOUNT OFF` sends
`DONEINPROC(MORE|COUNT, SELECT, 1)`), it stops and leaves the outputs to the terminal
`SQLMoreResults`.

**Resolution (what we do).** The RPC-tail look-ahead (`settle_rpc_terminator`) accumulates and
skips a `DONEINPROC` that has `MORE`, no `COUNT` and no `ERROR`/`ATTN`/`SRVERROR`, then keeps
reading `RETURNSTATUS`/`RETURNVALUE` until the final `DONEPROC`. Any other token is parked for
navigation, including a counted `DONEINPROC`.

**Authoritative source.** Live LocalDB packet capture above (driver `MSSQL_TDS_TRACE_LEVEL` debug
packet dumps from `network_transport`); msodbcsql 18.07.0001 output-delivery timing measured with
the e2e tests below.

**Pinned by.** `mssql-tds/src/connection/tds_client/tests/row_decoding.rs` +
`complete_current_result_drains_rpc_tail_and_captures_prepared_handle`;
`mssql-odbc/tests/e2e/tests/output_params_test.cpp` +
`ExhaustedFastPathReportsConversionWarningsAndErrorsOnce`, run against both drivers.

## MS-TDS 2.2.7.9 — `ENVCHANGE` type 17 (`TransactionEnded`) payload layout

**What the spec says / leaves open.** The `ENVCHANGE` type table in `[MS-TDS] 2.2.7.9` specifies
type 17 (`Transaction Ended`) with `NEWVALUE = %x00` (empty `B_VARBYTE`) and `OLDVALUE = B_VARBYTE`
(8-byte little-endian `ULONGLONG`), identical to types 9 (`Commit Transaction`) and 10 (`Rollback
Transaction`). However, the closing note in the same section ("The payload of NEWVALUE for ENVCHANGE
types 8, 11, and 17 and the payload of OLDVALUE for ENVCHANGE types 9, 10, and 12 is a ULONGLONG")
places the descriptor in `NEWVALUE` instead, contradicting the table (the table and note also
disagree on types 11 and 12).

**What really happens.** Production reference drivers handle type 17 differently and no live SQL
Server wire capture of type 17 is recorded in this repository yet:

- `msodbcsql` (`Sql/Ntdbms/sqlncli/tds/tds.h:452`, `Sql/Ntdbms/sqlncli/tds/Parse.cpp:4129-4146`,
  `485-491`) strictly requires `cbNewLen == 0` and `cbOldLen == sizeof(ULONGLONG)` for
  `ENV_XACTEND` (`0x11`) — raising a protocol error otherwise — and clears `m_ulXactID` in
  `FinishConnXact`.
- `Microsoft.Data.SqlClient`
  (`src/Microsoft.Data.SqlClient/src/Microsoft/Data/SqlClient/Parser/TdsParser.cs:3510-3561`,
  `2923-2945`) reads all six transaction `ENVCHANGE` subtypes tolerantly in `TryProcessEnvChange`
  (`0` or `8` bytes on either side) and clears `_currentTransaction` / `_retainedTransactionId` on
  `ENV_TRANSACTIONENDED` regardless of which side carried the descriptor.
- `microsoft/go-mssqldb` (`token.go:93,371-379`) defines `envTranEnded = 17` and reads/discards two
  length-prefixed values without validating which side carries the descriptor; `FreeTDS`
  (`include/freetds/proto.h:119-128`) defines no type-17 constant and skips unknown `ENVCHANGE`
  types by length.

**Resolution (what we do).** In `EnvChangeTokenParser::parse`, require outer `token_length == 11`
(`TRANSACTION_DESCRIPTOR_ENVCHANGE_LEN`) and accept either `(new_len = 0, old_len = 8)` (table /
`msodbcsql`) or `(new_len = 8, old_len = 0)` (note / `SqlClient`), validating each 1-byte inner
length prefix *before* reading the 8-byte LE `u64` descriptor via `read_uint64()` and rejecting all
other outer or inner lengths with `Error::ProtocolError`. In
`ExecutionContext::capture_change_property`, always clear `transaction_descriptor` to `0` for
`EnvChangeTokenSubType::TransactionEnded` whichever side carried the ended descriptor.

**Authoritative source.** `[MS-TDS] 2.2.7.9` (`ENVCHANGE` table vs. closing note); `msodbcsql`
(`Sql/Ntdbms/sqlncli/tds/tds.h:452`, `Sql/Ntdbms/sqlncli/tds/Parse.cpp:485-491,4129-4146`);
`Microsoft.Data.SqlClient`
(`src/Microsoft.Data.SqlClient/src/Microsoft/Data/SqlClient/Parser/TdsParser.cs:2923-2945,3510-3561`).

**Pinned by.** `mssql-tds/src/token/parsers/envchange_parser.rs` +
`test_parse_transaction_ended_fixed_bytes`,
`test_parse_transaction_ended_accepts_descriptor_in_new_value`,
`test_parse_transaction_ended_rejects_invalid_descriptor_lengths`,
`test_parse_transaction_envchanges_reject_invalid_token_length`,
`test_parse_transaction_envchanges_reject_oversized_inner_length_before_reading`;
`mssql-tds/src/connection/execution_context.rs` +
`test_transaction_ended_env_change_clears_descriptor`.

## MS-TDS 2.2.7.9 — Transaction `ENVCHANGE` emission under MARS (TM vs. batch-owned T-SQL)

**What the spec says / leaves open.** `[MS-TDS] 2.2.7.9` specifies that transaction `ENVCHANGE`
types `8`–`12` are returned *"only if the transaction lifetime is controlled by the user, for
example, explicit transaction commands"*, that *"For operations that change only the value of
@@trancount, no ENVCHANGE stream is generated"*, that type `12` (`DefectTransaction`) applies to
DTC/bound-session defects, and that type `17` (`TransactionEnded`) applies *"in the bound session
case"*; `[MS-TDS] 2.2.6.9` adds that `TM_BEGIN_XACT` returns the descriptor in `ENVCHANGE` type
`8`. Nested TM requests returning bare `DONE` and absent types `11`/`12`/`17` in non-DTC/non-bound
sessions therefore follow the spec. What neither `2.2.7.9` nor `2.2.6.9` states is that under MARS
an explicit **batch-owned** T-SQL `BEGIN TRAN` (and its matching `COMMIT`/`ROLLBACK`) emits **no**
transaction `ENVCHANGE` `8`/`9`/`10` — and rolls back with error `3997` if left open at batch end
— whereas T-SQL `COMMIT`/`ROLLBACK` ending a TM-opened transaction *does* emit `ENVCHANGE`
`9`/`10`.

**What really happens.** Measured on SQL Server 2025 LocalDB (`17.0.4025.3`, named pipe, MARS TDS
7.4, 4,096-byte packets, plaintext; 105 replies across 7 logins, 109 `DONE`s, 74 witness rows;
both SIDs survived every case under the same SPID):

- Outer `TM_BEGIN_XACT`, full `TM_COMMIT_XACT`, and full `TM_ROLLBACK_XACT` (with no pending
  sibling output; `2.2.5.3.2` above lists the outcomes beside pending output) emitted `ENVCHANGE`
  `8` (`NEW`), `9` (`OLD`), and `10` (`OLD`) followed by `DONE(0x0000, CurCmd=0xFD, rows=0)`.
  Chained `TM_COMMIT_XACT` / `TM_ROLLBACK_XACT` with `fBeginXact` (with no pending sibling output;
  see `2.2.5.3.2` above beside pending output) emitted `ENVCHANGE 9`/`10` (`OLD`) → `ENVCHANGE 8`
  (`NEW`) → `DONE(0x0000, CurCmd=0xFD, rows=0)`.
- Nested `TM_BEGIN_XACT` and nested `TM_COMMIT_XACT` (matching `2.2.7.9`'s `@@trancount`-only
  rule), plus `TM_SAVE_XACT` and plain successful savepoint rollback (which leave `@@TRANCOUNT`
  unchanged), returned bare `DONE(0x0000, CurCmd=0xFD, rows=0)` with no `ENVCHANGE` (`@@TRANCOUNT`
  `2`/`1`/`1`/`1`).
- Savepoint rollback with `fBeginXact` returned `ERROR 3978` (severity 16, state 1) →
  `ENVCHANGE 10` (`OLD`) → `DONE(0x0002, CurCmd=0xFD, rows=0)` (see also `2.2.6.9` above).
- Plain savepoint rollback on SID 0 while SID 1 held unsent rows (stalled at 4 receive frames)
  returned `ERROR 3981` (severity 16, state 3) → `ENVCHANGE 10` (`OLD`) → `DONE(0x0002,
  CurCmd=0xFD, rows=0)` on SID 0; SID 1 still delivered all 8,192 rows → `DONE(0x0011,
  CurCmd=0xC1, rows=8192)` → `ERROR 3998` (severity 16, state 1) → duplicate `ENVCHANGE 10`
  (`OLD`) → `DONE(0x0002, CurCmd=0xFD, rows=0)` (see also `2.2.5.3.2` above).
- T-SQL `COMMIT` / `ROLLBACK` inside a SQL batch ending a **TM-opened** transaction emitted
  `ENVCHANGE 9` (`OLD`) / `10` (`OLD`) → `DONE(0x0000, CurCmd=0xD5|0xD2, rows=0)`.
- **Batch-owned** T-SQL `BEGIN TRAN` + `COMMIT` / `ROLLBACK` inside a SQL batch returned
  `DONE(0x0001, CurCmd=0xD4, rows=0)` → `DONE(0x0000, CurCmd=0xD5|0xD2, rows=0)` with **no**
  `ENVCHANGE`.
- Unclosed batch-owned T-SQL `BEGIN TRAN` at MARS batch end returned `DONE(0x0001, CurCmd=0xD4,
  rows=0)` → `ERROR 3997` (severity 16, state 1) → `DONE(0x0002, CurCmd=0xFD, rows=0)` with **no**
  `ENVCHANGE` and `@@TRANCOUNT = 0`.
- Subtypes `11` (`EnlistDtcTransaction`), `12` (`DefectTransaction`), and `17`
  (`TransactionEnded`) were not exercised on LocalDB in these non-DTC/non-bound cases and remain
  verified via wire-parser and state-machine unit fixtures.

**Resolution (what we do).** In dark-launched `TransactionState::apply_envchange`
(`mssql-tds/src/connection/mars/state.rs`), track only server-emitted connection-scoped
transaction `ENVCHANGE` subtypes (`8`/`9`/`10`/`11`/`12`/`17`) using `EnvChangeTokenParser`'s
per-subtype descriptor side (`8`/`11`/`12` on `NEW`, `9`/`10` on `OLD`, `17` on either side) with
CAS verification on non-TM responses — clearing active TM transactions ended by T-SQL
`COMMIT`/`ROLLBACK` and ignoring duplicate/stale `ENVCHANGE 10` notifications (as after
`3981`/`3998`), while batch-owned T-SQL transactions emit no `ENVCHANGE` and never mutate
connection-scoped state. `TransactionState::reset` clears `descriptor` to `0` and advances `epoch`
only on full `RESETCONNECTION` or reconnect (`RESETCONNECTIONSKIPTRAN` preserves the transaction).

**Authoritative source.** Live wire probe on SQL Server 2025 LocalDB (`17.0.4025.3`, named pipe,
MARS TDS 7.4, 4,096-byte packets, plaintext); `[MS-TDS] 2.2.7.9` and `2.2.6.9`.

**Pinned by.** `mssql-tds/src/connection/mars/state.rs` (`TransactionState::apply_envchange`,
`TransactionState::reset`) + `mssql-tds/src/connection/mars/tests/state_and_cache.rs` +
`transaction_state_cas_and_ambiguous_non_tm_begin_from_real_envchange_parser`.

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
works. A frame longer than 16,384 bytes cannot fit in one TLS record. Resets once blamed on any
record holding more than one frame were out-of-order `SYN`s (`MC-SMP 3.3.2.2`).

SQL Server's named pipes are message-type: each client write is one message, which it reads on its
own under the same limit, without TLS too. At packet size 8,000, messages of whole frames up to
8,016 bytes work and 8,032 bytes fail: SQL Server closes the pipe, and the client's next read fails
with `ERROR_PIPE_NOT_CONNECTED` (233). Small messages holding several frames work, for example a
`SYN` and a `DATA` frame with a 136-byte payload (168 bytes total: `16 + 16 + 136`), or two `FIN`s
(32 bytes).

**Resolution (what we do).** `SmpDriver` coalesces queued frames into one write only when
`Stream::delimits_writes()` is false (`SmpReadCell::coalesce_writes()`), as for a TCP stream. Over
TLS and over named pipes every frame, including graceful-shutdown `FIN`s, is written alone. That
holds for a pipe that login-only TLS leaves in the TDS 7.4 handshake wrapper too: the method has no
default, and every wrapper reports the stream it holds.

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
it); `mssql-tds/src/connection/transport/smp/io.rs` +
`read_cell_reports_delimits_writes_and_coalesce_writes_from_stream`;
`mssql-tds/src/connection/transport/network_transport.rs` +
`every_stream_wrapper_reports_whether_its_inner_stream_delimits_writes`;
`mssql-tds/src/connection/transport/named_pipes.rs` (`delimits_writes`).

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
these versions.

Beyond about 64 packets, credit stops being the limit; **ACK frequency** is. With 64 packets of
credit and an ACK every 16, the server still holds 31–60 credits after each burst of DATA, but its
bursts start about 150 µs after each client ACK, and each ACK costs it about 140 µs of sending time.
On 16 MiB `GENERATE_SERIES` reads (SQL Server 2025, median of 3 rotated repetitions, MiB/s with
TLS off / on; plain TDS ~700 / 485):
- `64 / 16` (base): `373 / 252`; `64 / 48` (too little headroom): `264 / 218`.
- `256 / 64`: `553 / 342`; **`256 / 128` (intermediate grown step)**: `488 / 373` (TLS on beats
  `256 / 64` with reps `368.4 / 372.6 / 414.0` MiB/s; TLS off showed wide run-to-run spread across
  the three reps, `480.1 / 487.5 / 608.1` MiB/s, with the top rep exceeding `256 / 64`'s median).
- `512 / 128`: `645 / 401`; `512 / 256`: `667 / 382`.
- `1024 / 16`: `454 / 257`; `1024 / 256`: `604 / 389`; **`1024 / 512` (max grown step)**:
  `634 / 410` (beats `1024 / 256` on both TLS off and on and sits near `1024 / 768` at `644 / 424`
  while retaining 512 packets of credit headroom).

On 32 MiB reads (SQL Server 2025, median of 3 rotated repetitions, TLS off / on), the full adaptive
policy (`auto`: `64/16 -> 256/128 -> 1024/512`) ran at `717 / 477` MiB/s vs fixed `1024/512` at
`714 / 444`, non-growing `64/16` (`nogrow`) at `500 / 245`, and plain TDS at `783 / 465`. In the
paired server-CPU sweep on the same workload, `auto` cut SQL Server CPU per MiB by ~47% vs `nogrow`
(`1.67 / 2.71` vs `3.13 / 5.08` ms/MiB), matching fixed `1024/512` (`1.66 / 2.71` ms/MiB; plain
TDS `1.50 / 2.16` ms/MiB).

At the base `64/16` window, measured workload rates separate by an order of magnitude: CPU-paced
queries ran at `14.2–16.3` MiB/s (~`15` MiB/s), cross-join sources at `175–220` MiB/s, and fast
`GENERATE_SERIES` streaming at `230–376 / 189–261` MiB/s (TLS off / on). Analytically, per-ACK
server cost is roughly `rate / (T · P) × 140 µs`: at `T = 16`, `P = 8000` bytes, `32` MiB/s
corresponds to ~`3.7%` ACK overhead (vs ~`34%` at `300` MiB/s) while still letting credit-limited
links up to ~`15–16` ms RTT (`512 KiB / 32 MiB/s`) grow. The `32 MiB/s` trigger was chosen from these
measured workload endpoints and the ACK-cost derivation rather than from a sweep over intermediate
trigger values.

**Resolution (what we do).** `SmpSessionCore` accepts a `SmpRecvWindow { base, max }` clamped to
`4..=64` base and `base..=1024` max (`INITIAL_SMP_WINDOW`, `MAX_SMP_RECV_WINDOW`,
`MAX_GROWN_SMP_RECV_WINDOW`). At the spec default (`base = max = 4`), it ACKs every 2 packets and
never grows. For wider windows, it ACKs every quarter window (`max(2, base / 4)`), and when a
reader retrieves a full window of the current response at 32 MiB/s or faster, it grows the window
×4 up to `max`, advertises the growth immediately, and ACKs every half window thereafter
(`max(base_threshold, window / 2)`). Growth beyond `base` is borrowed from a shared
`SmpRecvGrowthPool` so sessions sharing a pool cannot exceed its bounded credit, and is returned
once the session is past `FIN` with nothing left queued (or dropped). At most one `ACK` per session
is queued at a time and stamped with the latest `high_water_for_recv` via `stamp_ack_if_needed` (or
elided when an intervening `DATA` already piggybacked it).

**Authoritative source.** Empirical measurement against `mcr.microsoft.com/mssql/server`
`2017-latest`, `2019-latest`, `2022-latest`, and `2025-latest`.

**Pinned by.** `mssql-tds/src/connection/transport/smp/session.rs` +
`wide_window_admits_full_credit_and_acks_every_quarter`,
`retrieving_everything_sent_always_leaves_peer_credit`,
`one_queued_ack_per_session_carries_the_latest_window`,
`fast_reader_grows_its_window_and_acks_less_often`, `growth_needs_32_mib_per_second_of_payload`,
`growth_is_advertised_at_once_even_off_the_ack_schedule`,
`growth_pool_is_conserved_across_sessions`,
`state_machine_invariants_hold_under_interleaved_traffic_and_wraparound`.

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

Reference-driver divergence (`msodbcsql`): `Session::Close` (`Sql/Common/DK/sni/src/smux.cpp:645-741`)
unconditionally sends or queues `SMUX_FIN` whenever `!m_fBadConnection` and closes the physical
connection (`m_pSmux->InternalClose()`) only if that `FIN` cannot be sent or posted. Relying on a
transport-level `FIN` whenever a session closes would put the server SPID into the kill state if
any active or half-sent request escapes upper-layer cancellation, so `mssql-rs` settles active
sessions at the transport boundary or retires the physical connection without `FIN` instead.

**Resolution (what we do).** A session whose request may still run is never closed with `FIN`.
`NetworkTransport` records four facts (`smp_request_may_be_active`) that say whether a request may
still be active:
- part of a message is sent (`smp_request.mid_message`);
- a response is owed whose final `DONE`, or an `ATTENTION` acknowledgement, has not been read
  (`smp_request.response_owed && !smp_request.response_done`);
- an `INSERT BULK` preamble awaits its data (`awaiting_bulk_load`);
- an `ATTENTION` is unacknowledged (`attention_outstanding`).

`settle_smp_session` settles the session from those facts with `ATTENTION`, a header-only
`EOM | IGNORE`, or by reading the packets that frame a final `DONE` already read. When the session
cannot be settled — an `ATTENTION` is already outstanding, the transport failed, settlement fails
or times out, or the transport is dropped/closed/aborted while active —
`retire_if_request_may_be_active` retires the physical connection (`SmpSession::retire_connection`)
without emitting a session `FIN`, marking the multiplexer retired even if it already failed. It
does so only while one of the four facts still holds; otherwise only the session ends, as when a
response's or an `ATTENTION` acknowledgement's framing tail fails or its wait is dropped (unparsed
withdrawal answers that fail validation retire separately under `MS-TDS 2.2.1.7` because they may
have discarded connection-wide state tokens).
Graceful multiplexer shutdown (`SmpMultiplexer::shutdown(true)`) is the one exception: it `FIN`s
every session once the whole connection is closed for good, when no later request can meet the kill
state.

**Authoritative source.**
- Live SQL Server 2025 (`mcr.microsoft.com/mssql/server:2025-latest`), TLS off: empirical probe
  closing an active MARS session with `FIN` mid-batch (`WAITFOR DELAY`) and mid-send (8 MiB batch),
  then issuing `SELECT DB_NAME()` on a sibling session 2 ms and 5 s later (observing Msg 596 /
  Msg 3980 and connection reset). That measures the first two facts only: `awaiting_bulk_load` and
  `attention_outstanding` were not probed live and are treated as active by extension, so a wrong
  guess costs an unneeded `ATTENTION` or a retired connection, never the kill state.
- `msodbcsql` `Sql/Common/DK/sni/src/smux.cpp:645-741` (`Session::Close` sends/posts `SMUX_FIN` on
  `!m_fBadConnection`, calling `m_pSmux->InternalClose()` only on send/post failure).

**Pinned by.** `mssql-tds/src/connection/transport/network_transport/smp_io.rs` (`SmpSettlement`,
`smp_settlement`, `settle_smp_session`, `retire_if_request_may_be_active`) +
`mssql-tds/src/connection/transport/network_transport/smp_tests.rs`
(`dropping_a_smp_session_whose_request_may_run_retires_the_connection`,
`smp_retirement_after_eof_depends_on_active_work_at_drop_read_or_send`,
`close_and_abort_retire_smp_connection_only_when_request_may_be_active`,
`each_active_request_fact_alone_retires_the_connection_instead_of_a_fin`,
`a_smp_session_owed_a_response_is_settled_with_attention`,
`a_smp_session_holding_part_of_a_message_is_withdrawn`,
`a_smp_session_awaiting_bulk_data_is_settled_with_attention`,
`an_unacknowledged_smp_attention_leaves_its_session_unsettleable`,
`reentering_cancellation_after_dropped_attention_rejects_and_retires`,
`an_attention_acknowledgement_whose_framing_tail_fails_keeps_the_connection`,
`a_wait_dropped_in_an_acknowledgements_framing_tail_ends_only_the_session`);
`mssql-tds/src/connection/transport/smp/multiplexer/tests.rs` +
`a_requested_retirement_is_the_failure_reported`.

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
they wrap, the next free SID. `SmpShared::open_session_entry` allocates the SID and runs the caller's
`SYN`-enqueue closure under the same session-table lock, so `SmpDriver` stamps and writes `SYN`s to
the wire in SID order. Queuing the `SYN` after releasing that lock let concurrent opens overtake each
other (for example `SYN` 1 ahead of `SYN` 0), and SQL Server closed up to one connection in three
that opened four sessions at once, with or without TLS.

**Authoritative source.** Empirical, `mcr.microsoft.com/mssql/server:2025-latest`, plaintext and
TLS: tcpdump captures of the resets; SID allocation forced to start at 5, 65,530 or 100 counting
down, to step by 2, and to reuse the lowest free SID; 99,000 sessions on one connection across the
wrap. Reference driver: `dotnet/SqlClient`
`src/Microsoft.Data.SqlClient/src/Microsoft/Data/SqlClient/ManagedSni/SniMarsConnection.netcore.cs`
(`CreateMarsSession`) and `SniMarsHandle.netcore.cs` (its constructor sends `SMUX_SYN`).

**Pinned by.** `mssql-tds/src/connection/transport/smp/shared.rs` +
`session_table_allocates_monotonically_wraps_skips_occupied_and_detects_exhaustion`,
`open_session_entry_registers_and_rolls_back_atomically_on_failure`;
`mssql-tds/src/connection/transport/smp/driver.rs` +
`contended_opens_send_their_syns_in_sid_order`; `mssql-mock-tds/src/smp/tests.rs` +
`syn_skipping_ahead_of_the_next_new_sid_is_rejected`. The mock enforces the rule for every MARS
test.
