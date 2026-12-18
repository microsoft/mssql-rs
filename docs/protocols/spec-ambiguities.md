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
| `MS-TDS` | `2.2.7.9` | `ENVCHANGE` type 17 (`TransactionEnded`) payload layout | Require outer `Length = 11` and accept either `(0, 8)` or `(8, 0)` descriptor layout (validating inner lengths before reading), clearing `transaction_descriptor` to `0` either way |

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
