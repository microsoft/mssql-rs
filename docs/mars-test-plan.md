# MARS Test Plan & Spec-to-Test Traceability Matrix

Verification plan for MARS (`[MC-SMP]` + `[MS-TDS]`) across `mssql-rs` (tracked in `#953`). Additional layers and traceability rows land incrementally alongside each MARS PR.

Companion design document: [`docs/mars-design.md`](./mars-design.md).
Protocol references: [`docs/protocols/README.md`](./protocols/README.md), [`docs/protocols/spec-ambiguities.md`](./protocols/spec-ambiguities.md).

---

## 1. Test Layers & Validation Commands

| Layer | Purpose | Runner / Command |
| --- | --- | --- |
| Mock server protocol, fault-injection & reference-client tests | Server-side `[MC-SMP]` framing, multi-SID interleaving, flow-control stalls, split/empty/held-EOM output, prepared-handle RPC dispatch, raw-peer receive-rule matrix (`tests/raw_peer.rs`), and independent `Microsoft.Data.SqlClient` plaintext/TLS interoperability (`tests/sqlclient_reference.rs`) | `cargo nextest run --frozen -p mssql-mock-tds`, `cargo nextest run --frozen -p mssql-mock-tds --test sqlclient_reference --run-ignored only` (requires .NET 10 SDK + test certificates for TLS), and `cargo nextest run --frozen -p mssql-tds --test test_mock_server` |
