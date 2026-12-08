---
description: "Use when modifying core TDS/SMP wire protocol, I/O, token stream, authentication, encryption, or client code in mssql-tds/."
applyTo: "mssql-tds/**"
---

# mssql-tds Instructions

Crate-specific rules for `mssql-tds/`. Follow repository-wide conventions in
[copilot-instructions.md](../copilot-instructions.md).

## Layering & Layout

- Respect strict protocol layering: **Transport → IO (`packet_reader`/`packet_writer`) → Token
  stream → Message → Connection / Client API**. Do not let a layer reach past its neighbor.
- Follow module layout: `foo.rs` declares `pub mod` items; implementations live under `foo/`.
- Prefix core public types with `Tds` (`TdsClient`, `TdsTransport`, `TdsResult`, etc.); default new
  internal helpers to `pub(crate)`.

## Wire Correctness & Spec Discipline

- Consult the `[MS-TDS]` / `[MC-SMP]` specifications (via `docs/protocols/.local/section-index.md`
  and `MS-TDS.md` / `MC-SMP.md` when present locally, or the official links in
  [`docs/protocols/README.md`](../../docs/protocols/README.md)) and
  [`docs/protocols/spec-ambiguities.md`](../../docs/protocols/spec-ambiguities.md) before
  implementing or changing wire formats, framing, or state machines.
- Cite the exact `MS-TDS` / `MC-SMP` section in non-obvious wire comments
  ([`spec-cited-comments`](../skills/spec-cited-comments/SKILL.md)).
- Keep endianness explicit (`byteorder` / `*_le` / `*_be`). TDS is predominantly little-endian,
  while packet-header `Length`/`SPID` and `PRELOGIN` offsets/lengths are big-endian.
- Remember packet flush boundaries: `PacketWriter` buffers until `max_payload_size` overflow or
  `finalize()`; trace failure/cancellation blast radius both before and after a wire flush.

## Errors, Async & Performance

- Use `thiserror` error types and `TdsResult<T>`. Never `unwrap()`, `expect()`, or `panic!` on
  paths reachable from network bytes or caller input.
- Avoid blocking work on the Tokio runtime; thread cooperative cancellation through `CancelHandle`.
- Keep async futures compact: box large non-primitive fields in long-lived client-context structs
  and respect workspace `large_futures` / `await_holding_lock` lints.
- Keep `test-util` helpers gated behind `#[cfg(any(test, feature = "test-util"))]` — never leak
  test scaffolding into the default public API.
- Follow hot-path borrowing/zero-copy rules in [copilot-instructions.md](../copilot-instructions.md#performance-and-data-movement).
- Enforce compile-time field exhaustiveness on every `reset_*` / `clear_*` method of a pooled or
  reused struct — and recursively on every nested helper it delegates to — using `*self = Self::new()`,
  a full struct-literal overwrite, or `let Self { ... } = self;` destructuring rather than manual
  `self.field = ...` lists that silently miss newly added fields.

## Testing & Validation

- Put pure wire-logic unit tests in inline `#[cfg(test)]` modules with fixed-bytes oracles paired
  with round-trip and negative/boundary tests ([`protocol-to-tests`](../skills/protocol-to-tests/SKILL.md),
  [`tdd-protocol-slice`](../skills/tdd-protocol-slice/SKILL.md)).
- Prefer `mssql-mock-tds` for protocol-interaction tests; place live SQL Server integration tests
  under `mssql-tds/tests/` (see `mssql-tds/tests/TRANSPORT_TESTS_README.md`).
- Validate with `cargo bfmt`, `cargo bclippy` (including `cargo clippy --frozen -p mssql-tds --lib -- -D warnings`),
  and `cargo nextest run -p mssql-tds` / `cargo btest` (never bare `cargo test`).
