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
- Preserve cancellation semantics: dropping an in-flight I/O future marks the connection dead so
  `is_connection_dead()` reports true and deadpool `TdsManager` discards it rather than recycling
  a desynchronized session.
- When an async facade omits native timeout options, document the effective deadline and what
  dropping the future means for connection reuse and server outcomes. Trace each public entry
  point to the native defaults and verify that the public rustdoc exposes the contract.
- Keep `TdsManager` default recycling on native `RESETCONNECTION` (`reset_session()`), with
  `RecyclingMethod::Ping` remaining zero-I/O cached health check.
- Redact secrets (passwords, access tokens) in `Debug` output for `Config` and `AuthMethod`.
- When a facade method drains unread results before sending a request, test the drain failure
  through each entry point: leave a real SQL error unread, assert its exact diagnostic and unchanged
  server state when the session survives. A completed drain can still return a fatal diagnostic;
  when documenting reuse, exercise both nonfatal and fatal errors and check the next request.
- Check cancellation both during a pending drain and after dispatch. Before dispatch, hold the
  previous response open and assert connection retirement without a new request on the wire.
- If a transaction helper or doc example must own the outer transaction, or states which work
  is committed or undone, document that it requires a session with no active transaction. Test
  nesting against both the server's count and the persisted rows after an inner commit followed
  by an outer rollback.
- When documenting transaction state after a server error, name the session options that change
  it (`XACT_ABORT ON` can turn a statement-level error into a full rollback). When documenting an
  operation on a named server object such as a savepoint, state whether it consumes the object and
  what a repeated operation reaches once it is gone, including other objects sharing the name.
  Pin each claim live: once under each relevant option value, and by repeating the operation.
- Explain a method's behavior once, in its rustdoc. The README and `docs/` give a one-line
  summary and link there. Copies drift, so before adding a paragraph outside the rustdoc, ask
  whether a link would do.
- When a method accepts more than one kind of server name (a savepoint and a transaction name),
  state each kind's matching rules separately rather than inheriting another method's rules.
  Pin each kind live with a different-case name, and include a database whose collation differs
  from the server default.
- When one error variant can report opposite states (rejected before I/O vs. already acted on by
  the server), document how a caller tells them apart. List every source of that variant,
  including errors propagated from a drain or the native layer, not just the method's own
  returns. Pin each source with a test that asserts whether the request was sent and whether the
  connection is still usable.
- A live test that creates a server object outside the session, such as a database, must keep
  every step before its cleanup fallible (`?`), with no panicking helpers or accessors (use
  `Row::try_get`, not `Row::get`), so a failure can't skip the drop.
- For a method acting on a transaction-scoped named object, such as a savepoint, test it live
  against an object created by the facade and one created in T-SQL, in each transaction kind
  (facade, nested, T-SQL `BEGIN`, implicit), and in its main use case, such as recovering after
  a failed statement.

## Validation

- Run `cargo bfmt`, `cargo bclippy`, and `cargo nextest run -p mssql-rs` (or `cargo btest`). Test
  optional features (`time`, `jiff`, `serde`, `arrow`) when touching conversions or bulk copy.
