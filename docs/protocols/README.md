# Wire Protocol References

Protocol documentation used when implementing and verifying `mssql-tds`, `mssql-mock-tds`, and
sibling drivers.

## Official Specifications

- **[[MS-TDS]: Tabular Data Stream Protocol](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tds/)**
- **[[MC-SMP]: Session Multiplex Protocol](https://learn.microsoft.com/en-us/openspecs/windows_protocols/mc-smp/)**

## Committed Ledger

- [`spec-ambiguities.md`](./spec-ambiguities.md) — section-keyed record of verified places where
  `[MS-TDS]` or `[MC-SMP]` is silent, ambiguous, or disagrees with real SQL Server or
  reference-driver behavior.

## Optional Local Spec Cache (`docs/protocols/.local/`)

Full converted Markdown copies of Microsoft Open Specifications documents are intentionally not
committed to this repository (separate copyright/IPR notice and search noise).

For fast offline lookup by developers and coding agents, place converted copies under the
gitignored `docs/protocols/.local/` directory:

- `docs/protocols/.local/MS-TDS.md`
- `docs/protocols/.local/MC-SMP.md`
- `docs/protocols/.local/section-index.md`

Treat files under `docs/protocols/.local/` as read-only reference copies; when `.local/` is not
present, consult the official Microsoft Learn Open Specifications links above.
