---
description: "Use when modifying core TDS wire protocol, I/O, token stream, authentication, encryption, or client code in mssql-tds/."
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
- Validate the outer `Length` field of every length-prefixed token or sub-block — and each inner
  fixed-size field's length prefix — *before* consuming payload bytes (never call an unbounded
  `read_*_varbyte` helper before checking the length prefix) so a malformed outer or inner length
  cannot read into the next token, leave trailing bytes unparsed, or stall on network I/O. Test
  malformed outer lengths (`0`, short, `expected - 1`, `expected + 1`) paired with valid inner
  bytes and a trailing sentinel byte (asserting a protocol error with zero payload bytes
  over-read), malformed inner field lengths whose sum still equals the valid outer length, and a
  valid outer length paired with an oversized inner length (`expected + 1` with a trailing
  sentinel and `u8::MAX` with no extra bytes) asserting `ProtocolError` with the payload and
  trailing sentinel left unread.
- Remember packet flush boundaries: `PacketWriter` buffers until `max_payload_size` overflow or
  `finalize()`; trace failure/cancellation blast radius both before and after a wire flush.

## Errors, Async & Performance

- Use `thiserror` error types and `TdsResult<T>`. Never `unwrap()`, `expect()`, or `panic!` on
  paths reachable from network bytes or caller input.
- Avoid blocking work on the Tokio runtime; thread cooperative cancellation through `CancelHandle`.
- Restore acquired state on every exit. A session, token, lock or admission, spawned task, or
  server-side transaction is released through one RAII guard or one release path covering each
  `?`, early `return`, `break`, drop or cancellation at an `.await`, and timeout. For a server-side
  state change (BEGIN, SET, INSERT BULK), arm the guard *before* sending, disarm it only when the
  server confirms, and retire the session or connection when it drops still armed. When an async
  send or operation reconciles side effects that a callee may already have committed before
  yielding `Pending` (such as an atomic frame commit, end-of-message boundary, sequence counter, or
  reset dispatch), perform that reconciliation through an RAII drop guard armed before the `.await`
  so an external future drop leaves every state field and transport hook accurate even without a
  caller-side detach step. Reset
  per-request state at entry, and test the reset by crossing each way the previous request ended
  with the next request's entry. Test the release with an exit-kind matrix — success, a server
  error after the final DONE, an early server error, a client failure after admission but before
  the send, drop at each await, and timeout — each row asserting a sibling sees the state free.
  For post-`.await` commit reconciliation, test external future drop (poll to `Pending`, then drop
  the future) both before and after commit across non-final, final, header-only, and abort/ignore
  sends, plus direct owner drop without detaching.
- Charge every wait to one deadline. Derive one absolute deadline when an operation starts, from
  the caller's deadline or the operation's own timeout, and charge every await to it: admission,
  lock or barrier waits, the send and the response drain. A `timeout(budget, …)` whose budget is
  not derived from the remaining deadline lets the total exceed the caller's timeout. Every helper
  that waits on the operation's behalf takes that deadline as a parameter; a waiting helper whose
  signature accepts only a relative timeout cannot honor it, so treat that signature as a red
  flag. Work budgets follow the same rule: a poll, frame or byte cap is one per operation,
  charged by every consumer and never reset per call. Test with a delay injected at each wait
  before the response, waits inside helpers included: the total stays within the budget plus a
  small margin and fails with the timeout error, while rows that fit the budget still succeed.
  For retries, distinguish hitting the attempt limit from running out of time before the
  first attempt, between attempts or during the last one. Assert the error and admission count.
- Adopt the generation a request was admitted under. A path admitted with recovery allowed can
  return on a new connection generation, recovered by this call or by a sibling between the
  validity check and the admission; never reuse a handle or session captured before it. Install
  hooks and callbacks before starting the work that can fire them. Test recovery triggered by the
  call, recovery by a sibling between check and admit, and a failure before the hook would exist.
- Keep async futures compact: box large non-primitive fields in long-lived client-context structs
  and respect workspace `large_futures` / `await_holding_lock` lints.
- Keep `test-util` helpers gated behind `#[cfg(any(test, feature = "test-util"))]` — never leak
  test scaffolding into the default public API.
- Follow hot-path borrowing/zero-copy rules in [copilot-instructions.md](../copilot-instructions.md#performance-and-data-movement).
- Enforce compile-time field exhaustiveness on every `reset` / `reset_*` / `clear` / `clear_*`
  method of a pooled or reused struct — and recursively on every nested helper it delegates to —
  using `*self = Self::new()`, a full struct-literal overwrite, or `let Self { ... } = self;`
  destructuring rather than manual `self.field = ...` lists that silently miss newly added fields.
  When carrying or adding any `clear*`/`reset*` helper, sweep every touched `clear*`/`reset*`
  method in the diff for exhaustiveness before pushing.

## Testing & Validation

- For a stream wrapper used during TLS setup, which handshake entry points install it, and
  which wrappers survive TLS removal? Probe the underlying I/O through each entry point rather
  than testing only the wrapper in isolation. Add transparent wrappers to the write-boundary
  test for both byte streams and message-delimited streams, and rerun it on the combined head
  after merging a change to the stream trait.
- Put pure wire-logic unit tests in inline `#[cfg(test)]` modules with fixed-bytes oracles paired
  with round-trip and negative/boundary tests ([`protocol-to-tests`](../skills/protocol-to-tests/SKILL.md),
  [`tdd-protocol-slice`](../skills/tdd-protocol-slice/SKILL.md)).
- Pin every dark-launched protocol classifier or default-no-op trait hook in the commit that
  introduces it: pair a flag-matrix unit test with a counting or recording test implementation of
  the trait, and falsify it by dropping each bit from the classifier mask. Do not let a no-op
  default trait body leave the dispatch path unexercised until a later PR.
- When a refactor introduces a new transport or mode branch alongside an existing live path (such
  as atomic packet sends alongside byte-stream sends), pin every live-path mutation in unit tests
  too — including buffer/cursor restoration on pre-send early returns and committed-state
  advancement before post-send error returns — and verify each with a targeted mutant.
- Prefer `mssql-mock-tds` for protocol-interaction tests; place live SQL Server integration tests
  under `mssql-tds/tests/` (see `mssql-tds/tests/TRANSPORT_TESTS_README.md`).
- Validate with `.\scripts\bclippy.ps1` / `./scripts/bclippy.sh` (runs the production-config
  `cargo clippy --frozen -p mssql-tds --lib -- -D warnings` pass before workspace `cargo bclippy`),
  `cargo bfmt`, and `cargo nextest run -p mssql-tds` / `cargo btest` (never bare `cargo test`).
