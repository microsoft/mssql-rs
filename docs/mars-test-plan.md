# MARS Test Plan & Spec-to-Test Traceability Matrix

Verification plan for MARS (`[MC-SMP]` + `[MS-TDS]`) across `mssql-rs` (tracked in `#953`). Additional layers and traceability rows land incrementally alongside each MARS PR.

Companion design document: [`docs/mars-design.md`](./mars-design.md).
Protocol references: [`docs/protocols/README.md`](./protocols/README.md), [`docs/protocols/spec-ambiguities.md`](./protocols/spec-ambiguities.md).

---

## 1. Test Layers & Validation Commands

| Layer | Purpose | Runner / Command |
| --- | --- | --- |
| Mock server protocol & fault-injection tests | Server-side `[MC-SMP]` framing, multi-SID interleaving, flow-control stalls, split/empty/held-EOM output, prepared-handle RPC dispatch, split `LOGIN7` and `FEDAUTH_TOKEN`, and the raw-peer receive-rule matrix and TDS 7.4 wrapped-TLS MARS login (`tests/raw_peer.rs`) | `cargo nextest run --frozen -p mssql-mock-tds` and `cargo nextest run --frozen -p mssql-tds --test test_mock_server --test test_mock_server_tls --test test_mock_server_fedauth` |
