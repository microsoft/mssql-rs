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
| `MS-TDS` | `2.2.7.9` | `ENVCHANGE` type 17 (`TransactionEnded`) payload layout | `NEWVALUE` is 0 bytes and `OLDVALUE` is the 8-byte LE ended transaction descriptor (matching the section table, not the contradictory prose note) |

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
type 17 (`Transaction ended`) with `NEWVALUE` = `0` (empty `B_VARBYTE`) and `OLDVALUE` = 8-byte
little-endian transaction descriptor — identical to types 9 (`CommitTransaction`) and 10
(`RollbackTransaction`). However, an explanatory note later in the same section lists type 17
alongside types carrying `NEWVALUE`, contradicting the table.

**What really happens.** SQL Server emits `NEWVALUE` as length `0` and `OLDVALUE` as the 8-byte
little-endian descriptor of the transaction that ended. Every production reference driver parses
type 17 identically to `CommitTransaction`/`RollbackTransaction`.

**Resolution (what we do).** Parse `EnvChangeTokenSubType::TransactionEnded` (17) with empty
`NEWVALUE` (returning `0`) and 8-byte LE `OLDVALUE`, and update the transaction descriptor to `0`.

**Authoritative source.** `Microsoft.Data.SqlClient` (`TdsParser.cs` `ProcessEnvChange` case
`TransactionEnded`), `microsoft/go-mssqldb` (`tds.go` `envTransactionEnded`), and `FreeTDS`
(`token.c` `TDS_ENV_ENDTRANS`).

**Pinned by.** `mssql-tds/src/token/parsers/envchange_parser.rs` +
`test_parse_transaction_ended_fixed_bytes`, `test_parse_transaction_ended_rejects_nonempty_new_value`,
`test_parse_transaction_envchanges_reject_malformed_descriptors`,
`test_parse_transaction_envchanges_reject_invalid_token_length`,
`test_parse_transaction_envchanges_reject_oversized_inner_length_before_reading`;
`mssql-tds/src/connection/execution_context.rs` + `test_transaction_ended_env_change_clears_descriptor`.
