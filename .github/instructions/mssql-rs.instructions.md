---
description: "Use when modifying the high-level Tiberius-style Rust SQL Server driver under mssql-rs/."
applyTo: "mssql-rs/**"
---

# mssql-rs Driver Crate Instructions

Crate-specific rules for the `mssql-rs/` crate (high-level Tiberius-style Rust driver built on
`mssql-tds`). Follow repository-wide conventions in
[copilot-instructions.md](../copilot-instructions.md).

## Strict Crate-Level Clippy Lints

`mssql-rs/Cargo.toml` enables strict clippy lints (treated as errors under `cargo bclippy`):
- **No panics:** `unwrap_used`, `panic`, `todo`, `unimplemented`, `unreachable`,
  `indexing_slicing`, `string_slice`, `get_unwrap`, `unwrap_in_result`,
  `unchecked_time_subtraction`, `panic_in_result_fn`.
- **No silent drops / async hazards:** `let_underscore_future`, `let_underscore_must_use`,
  `unused_result_ok`, `map_err_ignore`, `await_holding_lock`, `await_holding_refcell_ref`,
  `large_futures`.
- **Explicit safety & exceptions:** `undocumented_unsafe_blocks`, `multiple_unsafe_ops_per_block`,
  `allow_attributes`, `allow_attributes_without_reason` (use `#[expect(..., reason = "...")]` when
  an exception is genuinely required).

## API & Behavioral Contracts

- Keep TDS protocol implementation in `mssql-tds`; `mssql-rs` provides ergonomic Rust APIs,
  parameter/row conversions, streaming, and deadpool integration.
- Preserve the separation between native root traits and Tiberius-compatible `compat` traits
  (`compat::FromSql`, `compat::ToSql`, `Row::try_get_compat`) documented in
  [mssql-rs/docs/data-api-compatibility.md](../../mssql-rs/docs/data-api-compatibility.md).
- Parameter conversions (`ToSql::to_sql`, `IntoSql::into_sql`, `Query::bind`, `IntoRow::into_row`)
  are fallible (`Result`) and must fail before starting wire I/O or invalidating the connection.
- Preserve cancellation semantics: dropping an in-flight `Client` I/O future marks the connection dead so
  `is_connection_dead()` reports true and deadpool `TdsManager` discards it rather than recycling
  a desynchronized session. On a MARS connection, dropping an in-flight `Request` operation poisons
  that request, and dropping the `Request` settles its session when safe so the client and sibling
  requests stay usable. An unfinished request that ran inside or changed the shared transaction,
  carried a dispatched unacknowledged reset, or is already unsettleable retires the physical
  connection immediately even if transport cleanup could otherwise succeed, as does failed or
  timed-out settlement ([mssql-rs/README.md](../../mssql-rs/README.md)).
- Keep `TdsManager` default recycling on native `RESETCONNECTION` (`reset_session()`), with
  `RecyclingMethod::Ping` remaining zero-I/O cached health check.
- Redact secrets (passwords, access tokens) in `Debug` output for `Config` and `AuthMethod`.

## Validation

- Run `cargo bfmt`, `cargo bclippy`, and `cargo nextest run -p mssql-rs` (or `cargo btest`). Test
  optional features (`time`, `jiff`, `serde`, `arrow`) when touching conversions or bulk copy.
