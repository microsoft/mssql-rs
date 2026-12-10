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
| `MS-TDS` | `2.2.1.7` / `3.2.5.9` | The reset acknowledgment of a cancelled carrier | SQL Server sends ENVCHANGE 18 ahead of DONE_ATTN, and may finish a request an ATTENTION follows at once before acknowledging it; `mssql-mock-tds` cancels at once and sends the acknowledgment a cancelled request still owes ahead of its DONE_ATTN |
| `MS-TDS` | `2.2.5.3.2` | MARS `ALL_HEADERS` `OutstandingRequestCount` | `mssql-mock-tds` checks the Transaction Descriptor header's presence and size, not its values: `Microsoft.Data.SqlClient` sends its open-result count, so a second concurrent autocommit reader carries `2` |
| `MS-TDS` | `2.2.5.3.3` | Rejecting a Trace Activity header below TDS 7.4 | The spec names no error; `mssql-mock-tds` answers with its own stand-in, ERROR 50000 and `DONE_ERROR`, keeps the connection and records the violation; SQL Server's error is unverified |
| `MS-TDS` | `2.2.5.4.3` / `2.2.7.4` | `INTNTYPE` columns without `fNullable` | Set `fNullable` on `INTNTYPE` columns; `Microsoft.Data.SqlClient` reads a non-nullable `INTNTYPE` column as fixed-length and misreads its length byte as data |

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
against live SQL Server.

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
