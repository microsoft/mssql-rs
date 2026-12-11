# MARS Test Plan & Spec-to-Test Traceability Matrix

Verification plan for MARS (`[MC-SMP]` + `[MS-TDS]`) across `mssql-tds`, `mssql-mock-tds`, `mssql-odbc`, `mssql-rs`, `mssql-py-core`, and `mssql-js`.

Companion design document: [`docs/mars-design.md`](./mars-design.md).
Protocol references: [`docs/protocols/README.md`](./protocols/README.md), [`docs/protocols/spec-ambiguities.md`](./protocols/spec-ambiguities.md).

---

## 1. Test Layers & Validation Commands

| Layer | Purpose | Runner / Command |
| --- | --- | --- |
| Mock server protocol & fault-injection tests | Deterministic multi-SID interleaving, 10-session cache telemetry, window stalls, split/coalesced/empty/oversized `DATA`, dirty-drop matrix, `RESETCONNECTION` & `SessionRecovery` races, legacy TDS < 7.2 rejection | `cargo nextest run -p mssql-mock-tds` and `cargo nextest run -p mssql-tds --test ...` |
