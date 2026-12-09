# MARS Test Plan & Spec-to-Test Traceability Matrix

Verification plan for MARS (`[MC-SMP]` + `[MS-TDS]`) across `mssql-tds`, `mssql-mock-tds`, `mssql-odbc`, `mssql-rs`, `mssql-py-core`, and `mssql-js`.

Companion design document: [`docs/mars-design.md`](./mars-design.md).
Protocol references: [`docs/protocols/README.md`](./protocols/README.md), [`docs/protocols/spec-ambiguities.md`](./protocols/spec-ambiguities.md).

---

## 1. Test Layers & Validation Commands

| Layer | Purpose | Runner / Command |
| --- | --- | --- |
| Wire & state-machine unit tests | Independent-oracle fixed-bytes, round-trip, boundary, wraparound, negative, and linearization tests | `cargo nextest run -p mssql-tds --lib smp` / `mars` / `envchange` / `session_recovery` |
| Mock server protocol & fault-injection tests | Deterministic multi-SID interleaving, 10-session cache telemetry, window stalls, split/coalesced/empty/oversized `DATA`, dirty-drop matrix, `RESETCONNECTION` & `SessionRecovery` races, legacy TDS < 7.2 rejection | `cargo nextest run -p mssql-mock-tds` and `cargo nextest run -p mssql-tds --test ...` |
| Full workspace gate | Formatting, clippy (`-D warnings`), workspace coverage tests | `.\scripts\bfmt.ps1`, `.\scripts\bclippy.ps1`, `cargo btest` |

---

## 2. Spec-to-Test Traceability Matrix

Status column tracks verification (`Planned` -> `Implemented` -> `Verified`). Every normative `[MC-SMP]` and MARS-relevant `[MS-TDS]` section and driver contract must reach `Verified` with an independent-oracle test before completion.

### 2.1 `[MC-SMP]` Wire Format, State Machine & Flow Control

| Spec Section | Requirement | Oracle Kind | Crate & Test Name(s) | Status |
| --- | --- | --- | --- | --- |
| `MC-SMP 2` / `2.2.1` | 16-byte LE header (`SMID=0x53`, `FLAGS`, `SID`, `LENGTH`, `SEQNUM`, `WNDW`) | Fixed-bytes + negative | `mssql-tds`: `smp::header::tests::syn_matches_spec_4_1_bytes`, `rejects_invalid_smid`, `rejects_length_below_header`, `rejects_oversized_frame_length` | Verified |
| `MC-SMP 2.2.1.1` | Single-bit mutually exclusive `FLAGS` (`0x01`, `0x02`, `0x04`, `0x08`); reject combinations | Fixed-bytes + negative | `mssql-tds`: `smp::header::tests::rejects_invalid_and_combined_flags` (`0x00`, `0x03`, `0x06`, `0x0F`, `0xFF`) | Verified |
| `MC-SMP 2.2.2` / `4.1` | `SYN` packet (`LENGTH=16`, `SEQNUM=0`, `WNDW=4`) | Fixed-bytes (Spec §4.1) | `mssql-tds`: `smp::header::tests::syn_matches_spec_4_1_bytes`; `mssql-mock-tds`: `smp::tests::syn_establishes_session_and_fin_handshake_recycles_sid`, `smp::tests::telemetry_records_packets_windows_and_acks` | Verified |
| `MC-SMP 2.2.4` / `4.4` | `FIN` packet (`LENGTH=16`, stable `SEQNUM`) | Fixed-bytes (Spec §4.4) | `mssql-tds`: `smp::header::tests::fin_matches_spec_4_4_bytes`; `mssql-mock-tds`: `smp::tests::syn_establishes_session_and_fin_handshake_recycles_sid` | Verified |
