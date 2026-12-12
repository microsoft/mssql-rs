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
- Restore acquired state on every exit. A MARS session, token, lock or admission, spawned task, or
  server-side transaction is released through one RAII guard or one release path covering each
  `?`, early `return`, `break`, drop or cancellation at an `.await`, and timeout. For a server-side
  state change or multi-phase server expectation (BEGIN, COMMIT, ROLLBACK, SAVE, SET, INSERT BULK),
  arm the guard or obligation *before* or atomically at wire EOM commit (never only after parsing
  the response, and clearing any pre-send arm on non-EOM withdrawal or session cache check-in),
  clear or disarm it *only* on a confirmed server outcome (normal completion through final
  `!done.has_more()`, confirmed SQL error through final `DONE`, or a `DONE_ATTN`-settled
  interruption with all control tokens replayed) or a proven-unsent pre-dispatch error
  (`!send_attempted`), reset any stale settled-interruption flag at the entry of each response
  drainer, drop the guard before releasing admission tokens or transaction barriers, and retire
  the session or connection (including non-MARS `Direct` transport death and disabling session
  recovery) whenever the outcome is ambiguous or the guard drops still armed (including after a
  malformed complete-EOM response where `smp_response_owed` is already `false`, and after an
  ambiguous post-data `DONE` drain); test malformed complete-EOM responses across every operation
  and client path (primary, request, leased, and non-MARS `Direct`) alongside proven-unsent,
  SQL-error (including `DONE_MORE` + final `DONE` and asserting the obligation is cleared), and
  `DONE_ATTN`-settled controls. For an async
  graceful close or transport shutdown, take ownership of the stream or arm an abort-on-drop guard
  before the first `.await` (and disarm it only once shutdown finishes cleanly) so an outer timeout
  or cancellation that drops the future and its inner timer while the caller retains the client
  still aborts the wedged transport and marks the handle dead without aborting a clean close; test
  outer-timeout cancellation at every shutdown `.await` while retaining the client alongside a
  non-cancelled clean-close control asserting `abort()` was not called. Before sending a
  shared connection-wide operation (such as a transaction request) from a wrapper handle that can
  retain an attached session from a direct-session escape hatch, settle any acknowledged carrier
  guard and release or settle any finished or abandoned non-open session first so a pending framing
  tail or unread response is waited for under the transaction barrier while open result sets stay
  attached. When a retained child or leased session drops an awaited call mid-operation, keep its
  in-flight mark for drop-time settlement and poison the child client permanently so every
  subsequent sync or async call on that handle fails immediately with `UsageError` (while leaving
  legitimate nested calls unaffected and keeping the physical connection alive once released).
  Likewise, when a session-local failure marks a retained child transport `known_dead` while
  leaving the shared physical connection alive, both the command-entry liveness check and the
  low-level transport `send` must reject the retired transport with `ConnectionClosed` before
  re-syncing, resetting its reader, or writing on the wire; test follow-up commands and direct
  writes on a session-locally retired child transport asserting zero wire traffic, preserved
  reader buffer, and a healthy physical connection for fresh sessions.
  When a wrapper handle automatically returns its inner session to a cache once a
  response ends, preserve every post-completion query, status, classification, attention, and
  completion-status return value (matching the underlying client across fresh, mid-result,
  post-auto-release detached, multi-result, exhausted, post-attention, and new-command states)
  instead of returning a default or skipping detached state transitions after release; pin this
  with a side-by-side differential parity test covering every public method on the wrapper against
  the underlying client across all lifecycle states. Reset
  per-request state at entry, and test the reset by crossing each way the previous request ended
  with the next request's entry. Test the release with an exit-kind matrix — success, a server
  error after the final DONE, an early server error, a malformed/protocol-error or mid-row `FIN`
  response that retires only this session (`SmpSettlement::Close` / `Discard` / known-dead
  transport) while retaining the failed request handle and preserving diagnostics (alongside a
  live `FinReceived` control with unread rows that must stay attached), a client failure after
  admission but before
  the send, drop at each await, and timeout — each row asserting a sibling sees the state free
  (including unbounded `wait_for_mars_idle()` and sibling internal-transaction bulk copy).
- Refuse conflicting re-entry while a handle holds a shared barrier guard, an unsettled carrier
  guard, or a parked operation across caller-driven steps. Any `&self` or `&mut self` entry point
  on a handle that acquires the exclusive side of a barrier, waits on a carrier gate, or starts
  another command on the same session must either settle its own guard first or reject with
  `UsageError` before waiting — in particular, `&self` shared-admission entry points exposed via
  `Deref<Target = Client>` on child/leased sessions cannot settle the session's or outer wrapper's
  carrier guard or framing tail and must fail fast with `UsageError`, directing callers to the
  mutable API. Test every conflicting entry point under unbounded options inside a short timeout
  wrapper (including reset-carrying child sessions after `close_query`), verify the parked stream
  or mutable transaction API still completes cleanly, and keep a cross-handle control proving a
  separate handle still waits and succeeds.
- Charge every wait to one deadline. Derive one absolute deadline when an operation starts, from
  the caller's deadline or the operation's own timeout, and charge every await to it: admission,
  lock or barrier waits, the send and the response drain. A `timeout(budget, …)` whose budget is
  not derived from the remaining deadline lets the total exceed the caller's timeout, and when a
  pre-send claim or settlement wait derives a fresh deadline for a step without an earlier clock,
  carry that same deadline into the subsequent request so the wait is never lost between steps.
  Every helper
  that waits on the operation's behalf takes that deadline as a parameter; a waiting helper whose
  signature accepts only a relative timeout cannot honor it, so treat that signature as a red
  flag. Work budgets follow the same rule: a poll, frame or byte cap is one per operation,
  charged by every consumer and never reset per call. Test with a delay injected at each wait
  before the response, waits inside helpers included: the total stays within the budget plus a
  small margin and fails with the timeout error, while rows that fit the budget still succeed.
- Adopt the generation a request was admitted under, and evaluate every lifecycle-transition
  precondition atomically under the lifecycle lock in one documented lock order. A path admitted
  with recovery allowed can
  return on a new connection generation, recovered by this call or by a sibling between the
  validity check and the admission; never reuse a handle, session, physical connection ID,
  negotiated feature setting, or connection trace captured before it. Install hooks and callbacks
  before starting the work that can fire them. Never sample transaction, session-recovery, or
  overlap state outside the lifecycle lock and then act on it after taking the lifecycle lock
  (nor push into a session cache after releasing the lifecycle lock); test concurrent state
  updates (such as a buffered `BEGIN` completing or `SESSIONSTATE` disabling recovery) racing a
  lifecycle transition while holding the lifecycle lock. Test recovery triggered by the call,
  recovery by a
  sibling between check and admit (checking idle primary getters, traces, and connection-affinity
  rejection without sending), and a failure before the hook would exist.
- Keep batch-local environment getters isolated from concurrent siblings under MARS, and refresh
  retained child sessions at every new command boundary. While a request, session lease, or
  admitted primary holds an open batch or active streamed write, its environment getters (database,
  language, character set, collation, and derived code page) must read the session's own copy
  rather than the connection's published environment; only an idle handle falls back to the
  published default.   Conversely, whenever a retained child session starts a new command, refresh its local
  environment from the shared environment (and re-sync an uncertain environment when alone outside
  a transaction and outside any held transaction barrier) before encoding or running
  collation-dependent parameter validation (keeping only collation-independent structural checks
  before admission/resync, so stale wide collations never reject valid narrow values), while
  suppressing duplicate
  probes for commands whose outer admission wrapper already ran resync (using an RAII-cleared
  call scope and a version-keyed one-shot skip for direct-session checkouts so early errors or
  open-row handoffs never leak suppression). Test every getter on every
  handle against both a sibling's completed environment switch and this session's own uncommitted
  switch, test a retained session running a `varchar` RPC after a sibling's collation-changing
  `USE` (with wire-byte assertions) plus open-response and active-stream preservation, and test
  that an invalidated admission probe does not double-probe while subsequent retained-session
  commands still resync. Likewise, every batch-closing site on a client — not only primary session
  release or explicit `close_query` — must settle dirty batch-local environment changes immediately
  when `has_open_batch` flips to `false` (committing on clean completion via final row `DONE`,
  RPC-tail `complete_current_result`, `NoRows`/`End` boundaries, cursor RPCs, bulk loads, or
  prepared batches; aborting on SQL errors, drain failures, `Continue`-mode failed statement end,
  or `ATTENTION` normalization) while never publishing prematurely while `has_open_batch` stays
  `true`; test retained child sessions (`MarsSessionLease` and `acquire_session_mut`) exhausting
  collation-switching queries and RPCs without `close_query()`, asserting sibling wire-byte
  collation parity and multi-result non-premature publication. Apply the same overlap guard symmetrically to BOTH lookup and insertion
  of any database-keyed shared cache (such as Always Encrypted query metadata): a warmed cache
  entry must be bypassed whenever the requesting session overlapped another request whose unread
  response may already have switched the server's database.
- Keep async futures compact: box large non-primitive fields in long-lived client-context structs
  and respect workspace `large_futures` / `await_holding_lock` lints.
- Keep `test-util` helpers gated behind `#[cfg(any(test, feature = "test-util"))]` — never leak
  test scaffolding into the default public API.
- Follow hot-path borrowing/zero-copy rules in [copilot-instructions.md](../copilot-instructions.md#performance-and-data-movement).
- Enforce compile-time field exhaustiveness on every `reset_*` / `clear_*` method of a pooled or
  reused struct — including in-place command-boundary resets on a primary client or retained lease,
  not only pool or cache return, and recursively on every nested helper it delegates to — using
  `*self = Self::new()`, a full struct-literal overwrite, or `let Self { ... } = self;`
  destructuring rather than manual `self.field = ...` lists that silently miss newly added fields.

## Testing & Validation

- For a live test requiring distinct server settings, ask whether a fixture value can equal the
  server default. Select or create distinct settings explicitly, and test the selection with both
  a matching and a different default; retain an assertion that the observed settings differ.
- Put pure wire-logic unit tests in inline `#[cfg(test)]` modules with fixed-bytes oracles paired
  with round-trip and negative/boundary tests ([`protocol-to-tests`](../skills/protocol-to-tests/SKILL.md),
  [`tdd-protocol-slice`](../skills/tdd-protocol-slice/SKILL.md)).
- Prefer `mssql-mock-tds` for protocol-interaction tests; place live SQL Server integration tests
  under `mssql-tds/tests/` (see `mssql-tds/tests/TRANSPORT_TESTS_README.md`). Every test telemetry
  helper returning mock connection details must assert the mock's recorded `protocol_violations`
  list is empty before returning so every telemetry-based success check enforces wire conformance.
- Validate with `.\scripts\bclippy.ps1` / `./scripts/bclippy.sh` (runs the production-config
  `cargo clippy --frozen -p mssql-tds --lib -- -D warnings` pass before workspace `cargo bclippy`),
  `cargo bfmt`, and `cargo nextest run -p mssql-tds` / `cargo btest` (never bare `cargo test`).
