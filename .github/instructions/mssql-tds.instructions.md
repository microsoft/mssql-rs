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
- Encapsulate protocol state-machine internals: keep transition, sequence/window accounting, and
  queue fields private and expose only minimal read-only `&self` accessors needed by callers so
  external code cannot bypass validated transitions (inline `#[cfg(test)]` modules can inspect
  private fields directly without widening visibility).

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
- Keep fallible protocol state transitions atomic: validate inputs and construct any fallible wire
  header or length encoding *before* advancing sequence numbers, credit/window watermarks, or
  rate-accounting fields so a rejected call leaves the state machine intact. Test each error exit
  of a mutating transition by asserting that accounting state is unchanged and that the next valid
  transition emits the unskipped sequence and owed credit.
- Gate every follow-up and teardown frame on wire-committed open state: when an entity is inserted
  into a shared session table before its opening handshake frame is stamped to the wire, every
  outbound emission path — including graceful-shutdown sweeps and direct control or data commands —
  must check that the opening frame was wire-committed before emitting follow-up frames.
  *Audit question:* can a concurrent open queued behind graceful shutdown, or a direct control/data
  command on a newly registered entry, emit a follow-up frame for an entity whose opening frame
  never reached the wire? *Required test shape:* queue graceful shutdown before registering a new
  entity (placing its open command behind shutdown) and drive direct data/control/close commands on
  an unstamped entry, asserting zero wire frames for the unstamped ID and clean table/credit
  cleanup, and falsify by removing the open-committed guard at each site.
- Attach coalesced duplicate control-frame waiters to the active batch flush by session instance
  identity, and release rejected unstamped open registrations under the same identity check: when
  a batching driver dequeues a duplicate idempotent close/control command in the same unflushed
  batch as the first command for that entity — or rejects/drains an unstamped open or close command
  during graceful teardown or terminal drain — close the unstamped entry, wake its waiters, and
  remove it from the shared ID table only if `Arc::ptr_eq` matches the slot owner, never by bare
  numeric IDs that can wrap and recycle across sessions, so neither stale duplicates nor late
  teardown opens leak registrations, evict a live session reusing the ID, or inherit its batch
  failure. *Audit question:* can a coalesced duplicate close waiter resolve `Ok(())` while its own
  entity's first close frame is still pending/failing, can a late open command rejected during
  pending teardown or terminal drain leak its session-table registration, or can a recycled numeric
  ID collide to evict another live session or inherit its batch error? *Required test shape:*
  coalesce two close commands for the same session across pending write/flush and write/flush error
  streams (both as first and subsequent frames in a batch), queue successive late opens after
  graceful-shutdown snapshotting (and on terminal drain) plus an isolated direct pre-open close
  (with no preceding failing data command to mask wakes), asserting immediate table cleanup, zero
  wire bytes, and wakeups for pre-registered reader and send-window waiters, add recycled-ID
  controls with a stale entry sharing a live numeric ID (asserting zero eviction and immediate
  `Ok(())` unaffected by the live session's batch error), and falsify each identity, cleanup, and
  waiter-wake check independently.
- Preserve relational constructor invariants across asymmetric clamping: when a configuration type
  holds coupled bounds with different upper limits (such as a fixed `base == max` range where
  `max`'s ceiling exceeds `base`'s), clamping each field independently can turn a fixed setting
  into an adaptive range. Preserve the fixed invariant in both the constructor and normalizer, and
  test constructor + normalizer against hand-computed literals at `below_min`, `min`, `max_base`,
  `max_base + 1`, and `u32::MAX` (plus an end-to-end consumer with a non-empty budget/pool).

## Errors, Async & Performance

- Use `thiserror` error types and `TdsResult<T>`. Never `unwrap()`, `expect()`, or `panic!` on
  paths reachable from network bytes or caller input.
- Avoid blocking work on the Tokio runtime; thread cooperative cancellation through `CancelHandle`.
- Do not assume one runtime drives everything. A consumer can give each connection its own
  `current_thread` runtime, which only makes progress inside that connection's `block_on`. A
  process-wide object (a cache, credential or client) therefore must not keep runtime-bound state
  between uses: no pooled connections, spawned background tasks or timers that a later caller on
  a different runtime depends on. Test shape: use the shared object from one `current_thread`
  runtime, leave that runtime idle, then use it from a second `current_thread` runtime under a
  timeout.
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
  with the next request's entry. A public request API that sends without its family's shared
  entry helper skips that reset and inherits the finished request's cancel handle and remaining
  timeout. *Audit question:* does every sibling API in the request family go through the shared
  entry? *Required test shape:* leave an already-cancelled cancel handle and a zero remaining
  timeout from a completed request, then assert each sibling succeeds, clears both, and that every
  response read received the sibling's own budget rather than the stale one (record the budget
  the transport's read was given; an in-memory transport never expires a zero budget, so a
  cleared field alone cannot fail). When a change routes an API through the shared entry, grep
  comments that name it as a bypass (`git grep -n '<api>'`), including ones that arrive by merge
  from a concurrent PR, and update them. Test the
  release with an exit-kind matrix — success, a server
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
  charged by every consumer and never reset per call or per inner state-machine arm — including
  teardown fan-out and partial-I/O (`Ok(small)` / `Interrupted`) loops inside a budgeted poll
  driver (hoist operation counters outside the outer loop so consecutive frames/batches in one
  poll share the cap). When a shared `&mut budget` is charged on either a direct-queued path or an
  inline-dispatched path (using a flag to avoid double charging), assert the exact post-call
  remaining budget on *both* paths starting from `budget >= 2` (so saturating subtraction cannot
  hide an overcharge) and continuing through `budget = 1 -> 0` exhaustion to verify `Pending` +
  self-wake, falsifying missing-charge, overcharge (`saturating_sub(2)`), and double-charge mutants
  independently. Mode-transition catch-up hooks inside a budgeted poll must charge the caller's
  remaining `&mut budget` and wake the driver at zero rather than minting a fresh budget; test
  both `remaining == 0` and partial remaining caps with ready sibling frames. Async queue pops,
  coalesced-buffer reads, and non-blocking enqueues bypass Tokio I/O's cooperative budget: call
  `tokio::task::coop::poll_proceed` (never nesting `RestoreOnPending` across inner Tokio I/O) and
  re-park unread bytes on `Pending`; test above Tokio's per-poll coop cap against a ready sibling,
  an expired deadline, and sibling cancellation, falsifying each coop guard and re-park step. Test
  with a delay injected at each wait before the response, waits inside
  helpers included: the total stays within the budget plus a small margin and fails with the
  timeout error, while rows that fit the budget still succeed. For retries, distinguish hitting
  the attempt limit from running out of time before the first attempt, between attempts or during
  the last one. Assert the error and admission count. Non-blocking or inline fast paths that accept
  an `Option<Instant>` deadline only to forward it on `Pending` must still reject an
  already-expired deadline (`Instant::now() >= deadline`), cancellation (`CancelHandle`), and
  transport death/abort (`is_dead()`) both at entry and again after acquiring any blocking
  session/state lock — before reserving credit, advancing sequence accounting, or writing to an
  immediately-ready stream. *Audit question:* does every fast path accepting a deadline or cancel
  handle check expiration, cancellation, and transport liveness before and after any blocking lock
  acquisition before mutating state or emitting wire bytes when the stream completes synchronously?
  *Required test shape:* call the fast path on an immediately-ready stream with an already-expired
  deadline or cancelled handle and under deterministic pre-lock contention that crosses the
  deadline or triggers cancel/abort/retire/death before the lock is acquired, assert zero bytes
  written and unchanged accounting (verified by a subsequent valid call emitting the unskipped
  sequence), and falsify each under-lock guard independently. Wrapping an untimed write in
  `timeout_at` does not prevent a late commit (`timeout_at` polls its future first), and
  `run_until_cancelled` favors a send ready on the same poll. For atomic sends, select
  cancellation first (`biased`), pass the absolute deadline to the commit point on every caller
  (pre-existing standalone cancellation wrappers included), and attach a shared-writer frame
  deadline only where expiry retires the connection anyway. *Audit question:* does any
  `timeout_at` wrapper still call an untimed send, or poll a cancellable atomic send ahead of
  cancellation? *Required test shape:* test expired-at-entry, credit-after-expiry, and
  cancel-with-credit across every settlement and standalone entry point (active and idle handles),
  asserting zero wire bytes and sibling survival when idle, and falsify each guard.
- Bound poll-driver teardown, partial I/O (including inline stream-borrowing helpers), half-close
  reads, and command-channel observation. Inside a full-duplex poll driver — and in every inline
  fast-path helper that borrows the stream lock on a caller thread — keep per-poll frame/operation
  caps enforced across graceful teardown fan-out, partial `poll_read`/`poll_write` loops (with
  counters hoisted outside the outer loop and incomplete inline reads charged against the caller's
  shared budget without advancing catch-up state), and repeated `Interrupted` retries (yielding,
  self-waking, or handing remaining partial writes off to the driver once the cap is reached) —
  and arm/fire the write-stall watchdog only
  when write/flush I/O actually returns `Poll::Pending`, never when a per-poll fairness yield
  (`BudgetReached`) pauses immediately-ready partial writes; keep any staged-queue predicate
  queried under the stream lock strictly `O(1)` via an incremental push/pop counter; drain
  physical reads during pending outbound teardown (including when graceful shutdown is *staged*
  behind a pending write or flush, treating peer EOF as half-close); defer peer EOF across
  command-budget boundaries only for the channel-length snapshot at EOF while immediately stopping
  inline I/O so an intervening inline read cannot record a fatal error; observe command-channel
  closure during active `Writing`/`Flushing` states so dropping the last sender never leaks the
  stream; and keep polling the command channel during graceful teardown so an explicit ungraceful
  shutdown preempts a wedged teardown write/flush/`poll_shutdown` (failing both shutdown waiters
  and rejecting trailing non-abort commands while ignoring sender drop so graceful teardown
  finishes). *Audit question:* can teardown fan-out, a driver or inline partial-I/O/`Interrupted`
  loop, or a linear staged-queue scan exceed the per-poll work cap while holding the stream lock;
  can a backpressured or half-closing peer deadlock or abort an active, staged, or past-budget
  graceful shutdown; or can dropping the last sender during a wedged write/flush or escalating to
  an ungraceful shutdown during wedged graceful teardown hang without aborting? *Required test
  shape:* drive > 2× budget multi-poll teardown across delimited and coalesced streams (including
  mid-shutdown abort preemption), driver and inline single- and multi-frame partial reads/writes
  (plus repeated `Interrupted` retries verifying self-wake/handoff, cancellation fairness, and
  unmodified catch-up state, exact-boundary idle yield, and expired-deadline partial-write vs.
  genuine `Pending` stall legs under `#[tokio::test(start_paused = true)]` with deterministic
  `tokio::time::advance` rather than real-clock `Instant::now() - 1ms` synchronous `Sleep` polls),
  small-duplex backpressured shutdown plus peer half-close EOF during active, staged
  (`Writing`/`Flushing`), and past-budget shutdown (with intervening inline read, non-shutdown EOF,
  and continuous-enqueue controls), last-sender drop during wedged `Writing`/`Flushing` (plus
  graceful-teardown sender-drop control), and explicit ungraceful shutdown preemption during wedged
  teardown `Writing`, `Flushing`, and `ShuttingDown` (asserting both shutdown waiters fail and
  trailing commands are rejected with credits released), falsifying each guard independently.
- Serialize paired per-entity flags and shared aggregate counters. Updating a per-entity atomic
  flag and a shared connection-wide counter (or packed count+epoch word) in separate unsynchronized
  steps lets a concurrent clear or opposing toggle interleave between them, underflowing the count
  or letting both callers miss a last-exit wake. Keep an `Acquire` atomic load fast path for
  unchanged steady-state calls if needed, serialize actual transitions under a per-entity mutex,
  and update the shared counter before publishing the flag (`Release`). *Audit question:* can a
  concurrent clear or opposing toggle observe a flipped per-entity flag before its paired shared
  counter update completes, leaving an idle final state with no caller observing the exit?
  *Required test shape:* deterministically pause between transition steps while a second thread
  clears or toggles, assert serialization, exact flag/count agreement, and that the exiting caller
  reports the last-exit transition, and falsify by removing the lock. Whenever a lock-free
  fast-path pre-check or try-lock is paired with an under-lock recheck or post-fence retry, also
  test the pre-lock/pre-retry race window with a deterministic `#[cfg(test)]` hook that applies
  the competing transition (clear, duplicate toggle, death, or unlock) before the lock or retry is
  acquired, assert exact state/accounting/error outcomes, and falsify by deleting the under-lock
  recheck or post-fence retry (and its flag reset).
- Adopt the generation a request was admitted under. A path admitted with recovery allowed can
  return on a new connection generation, recovered by this call or by a sibling between the
  validity check and the admission; never reuse a handle or session captured before it. Install
  hooks and callbacks before starting the work that can fire them. Test recovery triggered by the
  call, recovery by a sibling between check and admit, and a failure before the hook would exist.
- Advance epoch barriers per wait, drain synchronously before certifying reuse, and never
  acknowledge catch-up while a partial frame is buffered. When an async catch-up barrier compares
  an acknowledged epoch against the current epoch without minting a fresh generation on entry, a
  synchronous reuse predicate short-circuits on a cached `acknowledged == current` / idle flag
  without checking liveness and draining inline, or a read pass marks caught-up / `WouldBlock` on
  `Poll::Pending` while partial inbound frame bytes remain in the read buffer, an unread or
  mid-flight peer close notification (or dead/busy transport) can be certified safe for session
  reuse. *Audit question:* can an async catch-up barrier or synchronous reuse predicate return
  `true` when `acknowledged == current`, when the transport is dead/busy, or when an incomplete
  frame sits buffered in `rx` on `Poll::Pending`? *Required test shape:* invoke both async barriers
  and synchronous reuse checks with an unread peer termination at initial epoch 0 (streaming and
  idle), after a completed catch-up, under a dead transport, unread EOF, held stream (with an
  earlier stale-epoch acknowledgment for async waits), and split across two reads (partial header
  buffered on `Poll::Pending`), plus a real loopback `TcpStream` `current_thread` runtime test
  where peer close/EOF arrives outside `block_on` (verifying async catch-up yields via
  `tokio::task::yield_now` *before* minting the catch-up epoch so an already-runnable driver cannot
  acknowledge it with stale readiness before `park_yield` refreshes OS socket readiness, including
  an already-runnable driver leg, and synchronous reuse checks probe OS-level EOF via
  `is_connection_dead`), falsifying each guard independently.
- Keep async futures compact: box large non-primitive fields in long-lived client-context structs
  and respect workspace `large_futures` / `await_holding_lock` lints.
- On the connect and session-recovery reconnect paths, await large callee futures through `boxed`
  in `tds_connection_provider.rs` (its doc comment says why), not `Box::pin(f)`.
- Keep `test-util` helpers gated behind `#[cfg(any(test, feature = "test-util"))]` — never leak
  test scaffolding into the default public API.
- Access thread-locals on tracing and driver-callable paths with `LocalKey::try_with`, degrading
  to no context on `AccessError`. Hosts call drivers from exit handlers after the thread's
  thread-locals are destroyed, where `LocalKey::with` panics. Test by calling the path from a
  thread-local destructor.
- Follow hot-path borrowing/zero-copy rules in [copilot-instructions.md](../copilot-instructions.md#performance-and-data-movement).
- Enforce compile-time field exhaustiveness on every `reset` / `reset_*` / `clear` / `clear_*`
  method of a pooled or reused struct — and recursively on every nested helper it delegates to —
  using `*self = Self::new()`, a full struct-literal overwrite, or `let Self { ... } = self;`
  destructuring rather than manual `self.field = ...` lists that silently miss newly added fields.
  When carrying or adding any `clear*`/`reset*` helper, sweep every touched `clear*`/`reset*`
  method in the diff for exhaustiveness before pushing.
- Reject and retire on any outbound send or cancellation re-entry while a prior cancellation
  remains unacknowledged. *Audit question:* if a cancellation future drops after committing its
  packet, can re-entering any cancellation or send path emit a second frame instead of rejecting
  and retiring? *Required test shape:* poll-commit-drop each cancellation entry point, queue the
  first acknowledgement, re-enter every cancellation and send path, assert rejection, zero
  duplicate bytes, and retirement, and falsify each guard.
- Re-verify cleanliness across every inbound buffer tier (current packet, pending read buffer,
  partial-frame slice, and session receive queue) before returning `Ok` from any settlement,
  framing-tail, pre-send admission, or cancellation-acknowledgement drain, and arm an RAII drop
  guard once a multi-packet drain consumes a complete packet. Preserve a clean peer-close no-skip
  classification separately from response-skipping closes, never conflate a clean close with a
  protocol error, and persist unvalidated-withdrawal retirement obligations so a rejected reply,
  mid-drain drop, or peer close at any stage retires the shared connection. *Audit question:* can
  trailing bytes across any inbound tier, a dropped multi-packet drain, or a peer close around an
  unvalidated withdrawal leave stale bytes or unretired shared state behind? *Required test
  shape:* drive every settlement, send/tail, and cancellation exit with same-frame and
  separate-queued trailing bytes, clean peer-close/zero-byte controls, unread-vs-unframed
  precedence, disallowed-prefix consume-drop-retry, and peer-close orderings around unvalidated
  withdrawals (asserting retirement and sibling failure), falsifying each guard and buffer tier.
- Record terminal request completion before awaiting its framing tail, across every token kind and
  status the acceptance check admits, while invalidating the session if the tail wait drops
  unsettled state. *Audit question:* can an await or failure separate seeing a terminal token from
  recording completion, or does a narrower parser skip accepted token kinds/statuses? *Required
  test shape:* deliver each accepted terminal token kind/status without end-of-message, test
  missing-tail, invalid-tail, and dropped-wait cases through every entry point asserting local
  death and shared-connection survival, and falsify recording-after-drain and the drop guard.
- Repeat pre-send receive-queue checks at wire-stamp time on every inline and queued commit path,
  including bytes already read into the stream buffer (once a partial header names its frame).
  Roll back every recorded start fact only on a live-connection refusal (never on shared-connection
  failure), and settle a dropped queued sender as sent. *Audit question:* can inbound payload
  arrive between admission and stamping, or a stamp refusal leave stale start facts or misclassify
  shared failure? *Required test shape:* queue stale data behind an in-flight write and in the read
  buffer (header split before, at, and after the identifying byte) on each stamping path, plus
  dropped-queued-sender and shared-failure controls, asserting exact state restoration and
  exemptions.
- Propagate driver-published shared-transport death through every socket-free cached liveness
  check, and mark a logical handle dead on every closed or refused send — including per-session
  peer close while siblings stay alive. *Audit question:* does an untouched handle report dead
  before I/O on shared EOF/retirement, and does a per-session peer-close send mark only that
  handle dead? *Required test shape:* test untouched handles after shared EOF and sibling
  retirement plus per-session peer-close sends across idle, credit-wait, queued-start, and
  continuation paths, falsifying each liveness and rollback clause.

## Testing & Validation

- `cargo fmt` (and `cargo bfmt`) skips files pulled in with `include!`, such as
  `src/connection/tds_client/tests/*.rs`, and rustfmt leaves any statement it cannot fit in
  `max_width` as written. After editing those files, run `rustfmt --edition 2024 --check` on them
  and apply its changes to the lines you touched. Bind long `matches!` subjects to a local first.
- If a zero-length field means an omitted argument, can explicit empty input silently select a
  different operation? Test both inputs: assert the omitted form's wire bytes and reject the
  explicit empty form before changing command state or writing bytes. When an active resource
  could be discarded, seed its identity, assert it survives rejection, then release it normally.
- For a stream wrapper used during TLS setup, which handshake entry points install it, and
  which wrappers survive TLS removal? Probe the underlying I/O through each entry point rather
  than testing only the wrapper in isolation. Add transparent wrappers to the write-boundary
  test for both byte streams and message-delimited streams, and rerun it on the combined head
  after merging a change to the stream trait.
- For a buffering read wrapper, can an empty destination trigger a refill? Poll it with an idle,
  open source and require immediate success for an empty destination and `Pending` for a nonempty one.
- Put pure wire-logic unit tests in inline `#[cfg(test)]` modules with fixed-bytes oracles paired
  with round-trip and negative/boundary tests ([`protocol-to-tests`](../skills/protocol-to-tests/SKILL.md),
  [`tdd-protocol-slice`](../skills/tdd-protocol-slice/SKILL.md)).
- Pin every dark-launched protocol classifier or default-no-op trait hook in the commit that
  introduces it: pair a flag-matrix unit test with a counting or recording test implementation of
  the trait, and falsify it by dropping each bit from the classifier mask. Do not let a no-op
  default trait body leave the dispatch path unexercised until a later PR.
- When a refactor introduces a new transport or mode branch alongside an existing live path (such
  as atomic packet sends alongside byte-stream sends, or a dark-launched multiplexed backend
  alongside direct I/O), pin every live-path mutation in unit tests too — including buffer/cursor
  restoration on pre-send early returns and committed-state advancement before post-send error
  returns — and gate every new-mode-only guard or post-step cleanup to the new mode rather than
  letting it silently alter the live path. *Audit question:* does any guard, early return, or
  post-read drain added for a dark-launched mode also execute on the existing live mode without a
  live-mode test and description note, and does any caller doc comment still cite the old failure
  contract of a shared teardown helper whose ordering changed? *Required test shape:* pair each
  mode-gated guard with twin tests covering both the new mode (guard fires) and the existing live
  mode (prior behavior preserved), falsify both directions of the mode gate independently, and
  grep callers for doc comments referencing any changed teardown helper.
- Prefer `mssql-mock-tds` for protocol-interaction tests; place live SQL Server integration tests
  under `mssql-tds/tests/` (see `mssql-tds/tests/TRANSPORT_TESTS_README.md`).
- `cargo fmt` formats only files it reaches through `mod` declarations, so a file pulled in with
  `include!` (such as `connection/tds_client/tests/*.rs`) is never checked. *Audit question:* is
  any changed file reached only through `include!`? Run `rustfmt --edition 2024 --check <file>` on
  each such file and format the lines the change adds, keeping a trailing newline.
- A response consumer that loops past a non-final DONE (`DONE_MORE`, MS-TDS 2.2.7.6, or a batched
  RPC's `DONE_RPCINBATCH` sets) must read to the final DONE and
  route every read, decode, unexpected-token or token side-effect failure (an ENVCHANGE or
  SESSIONSTATE it rejects) through `retire_after_failed_drain` (which
  exempts an interruption whose ATTENTION settled), not a direct `mark_known_dead` or a bare `?`
  whose caller only closes the batch. Which error the caller sees is decided separately from where
  retirement happens. A consumer whose collected server ERRORs are the request's outcome (the
  Abort-mode drain after a statement error in `advance_to_result_boundary`,
  `consume_transaction_response`, the bulk-load `consume_done_token`) returns them as the primary
  error, with one exception: `ConnectionResetNotAcknowledged` keeps its variant (the bulk-load
  reader does this; the Abort drain and `consume_transaction_response` do not yet, tracked in
  #1253). Where the stream was dropped decides nothing here: a cancellation or timeout whose
  ATTENTION failed also dropped it, and collected ERRORs still outrank that. A consumer whose ERRORs
  would reach the caller only inside a successful result (a prepared-batch drain's per-set
  results, which retires before returning; `close_query` and the `Continue` walk via
  `abandon_failed_statement`, whose caller retires from the returned error type) returns the
  drain failure and logs the discarded ERRORs at every exit that fails the batch (read and
  side-effect failures, each at the top level and inside a nested row-set drain, DONE-error
  rejections, count mismatches), counting every one discarded (those already filed under
  completed parameter sets as well as the failing set's), without changing each exit's recovery
  policy; test the count per exit with ERRORs in a completed set, in the failing set, in both and
  in neither, driving read and side-effect failures separately (a malformed token fails the read,
  a well-formed but rejected one the side effect) at each nesting level, with the failing set's
  ERROR delivered at that level so the nested drain's collector is the one counted. Find the consumers by listing every production
  `next_response_token` and `receive_token` loop, not by name: a reader called something other
  than "drain" escapes a sweep by name. Then check each `?` and early `return` in it, including
  ENVCHANGE and SESSIONSTATE side effects and an unexpected-token arm, unless the caller keeps the
  batch open for a later retiring drain. When adding cleanup or error precedence to a reader,
  keep that reader's existing handling of `ConnectionResetNotAcknowledged`, whose site already
  dropped the stream: the same recovery state and the same error variant it
  returned before, so neither a new retire call nor a collected-ERROR precedence rule replaces
  it. Readers still differ in their recovery policy for it (some disarm by design), so do not
  impose one reader's policy on another as part of an unrelated fix. Cover that error, with and
  without a preceding nonfatal ERROR, under every reader the change touches. *Audit question:* what does the caller see, and is the connection reusable,
  when the stream ends or desyncs *after* a non-final DONE, with and without ERRORs before it?
  *Required test shape:* drive the public request entry over `DONE_MORE` → end of stream
  (transport loss: dead, recovery still armed) and ERROR → `DONE_MORE` → unexpected token (dead,
  recovery disarmed, and the error variant the site's precedence requires), plus a decode failure
  and a rejected side effect at the top level and inside a row set, with and without a preceding
  fatal ERROR that has already marked the connection dead. For each interruptible read newly
  routed through `retire_after_failed_drain` (a token read or a nested row-set drain; the
  synchronous ENVCHANGE and SESSIONSTATE handlers cannot raise a cancellation), add a
  cancellation whose ATTENTION the peer acknowledges only after the whole next message after the
  request equals the ATTENTION packet. Do not match a suffix of everything received or count
  end-of-message packets. Require the error the reader's precedence requires (the original
  cancellation, or a server ERROR collected before it where collected ERRORs are the outcome),
  the connection live, recovery armed, and a follow-up reading its own reply. For each synchronous protocol reject with unread data, assert that the stream closed
  (peer EOF) and that recovery is disarmed. On `[MC-SMP]`, a session's failure must end it in a
  way that matches whether its request may still run (`retire_if_request_may_be_active`). If
  DONE_ATTN arrived and only its framing tail failed, the request is over: the transport releases
  the session, the next non-ACK frame the peer reads is that session's FIN (not merely some FIN
  among other frames) while the transport is still alive, and a sibling session can still send. If the ATTENTION was never acknowledged, the request may still run, and
  a FIN can put the whole connection in the kill state (`docs/protocols/spec-ambiguities.md`,
  `MC-SMP 3.1.4.4`): retire the shared connection and send no FIN. Test both the explicit send
  and the interrupted read with the peer withholding DONE_ATTN, asserting immediate release of the
  session, peer EOF with no FIN, and a sibling send that fails. `SmpSettlement::Close` alone also describes a dead session that is still
  attached, so assert the release itself. Bound every client call in these tests, the setup
  request's send and the sibling's send included, and join every spawned peer under a timeout, so
  an assertion inside the peer fails the test with its own message rather than as a later symptom.
  An EOF or no-FIN oracle must tell a closed stream from a silent open one: read with a helper
  that returns nothing only at EOF and panics when its wait elapses, never one that also returns
  nothing on timeout. Falsify by
  removing the retire call at each site, by replacing it with an unconditional
  `abort_transport()`, and by flipping the precedence. Every read after a non-final DONE is a new
  `.await` the caller can drop: arm a request-boundary guard before the drain (a flag settled at
  both `begin_command` and `check_connection`, as for reset verification) and pin it with the
  external-drop shape (poll to `Pending` after `DONE_MORE`, drop, assert the next request through
  each boundary returns `Error::ConnectionClosed(_)`, not merely any error).
  `retire_after_failed_drain` drops the stream (`abort_transport`, no I/O) as well as marking it
  dead, because the drain stopped with tokens unread and some requests send without checking the
  cached dead flag. Preserve the settled-ATTENTION
  exemption. Does the warning claim retirement even when ATTENTION settled? Log the actual
  retirement outcome and assert it alongside connection liveness in the settled-cancellation test.
  Test stream retirement on a real local transport by queuing an unexpected token followed by a valid
  final DONE, then verify both a direct-send transaction request and DTC-address request fail
  instead of accepting that DONE.
- Until #982 lands, transaction-manager requests send without checking the dead flag, so retiring
  after an incomplete request must leave no stream behind (the rule still holds after #982).
  `NetworkTransport::close_transport` aborts the stream when its graceful shutdown fails or its
  future is dropped. Keep that release in the transport rather than relying on callers that log or
  `?` the close error. *Audit question:* if this shutdown fails or is cancelled, can a later
  `get_dtc_address` write onto the old stream? *Required test shape:* run the close over a real
  `NetworkTransport` whose stream's `poll_shutdown` fails (and one where it stays `Pending`, with
  the close future dropped). Then assert `get_dtc_address` returns `Error::ConnectionClosed(_)` and
  the peer receives zero bytes. Falsify by skipping the abort.
- Releasing a transport stream must drop every owner of the base socket, on success as well as
  failure: the TLS extraction handle shares it, so clearing only `stream` leaves the socket open
  (CLOSE_WAIT) until the transport itself drops. *Audit question:* when a path sets the stream to
  `None`, does it also clear every handle sharing that stream? *Required test shape:* close or
  abort a transport whose stream sits behind an extraction handle, then assert a peer write fails
  with `BrokenPipe` (stream dropped, not merely shut down). Falsify by leaving the handle set.
- A new cached dead-state input (a pending-response flag, a retirement marker) must feed every
  public liveness reader, not only `is_connection_dead`: forced probes and pre-send checks that
  read `connection_known_dead()` directly bypass it, and a socket peek sees the abandoned bytes as
  alive. *Audit question:* when a liveness input is added, or a liveness reader arrives by merge,
  does every reader that can be called before the next request boundary report that state?
  *Required test shape:* in the state's regression, assert each public reader (cached check and
  forced probe) reports dead over a healthy live peer, and falsify by reverting each reader to the
  transport flag.
- A response consumer decides "final DONE" with `DoneToken::ends_response()` for DONE (clear of
  `DONE_MORE`, MS-TDS 2.2.7.6) and DONEPROC (clear of both `DONE_MORE` and `DONE_RPCINBATCH`,
  2.2.7.8) and never ends on a DONEINPROC (2.2.7.7), matching the shared parser's response-end
  bookkeeping, not `!has_more()` alone. A code comment that claims which flags SQL Server actually
  sets must come from a live capture, not from the spec text. *Audit question:* does every
  DONE-family arm agree with `ends_response` on which token ends the response? *Required test
  shape:* for each DONE kind, put a non-`MORE` intermediate
  (DONEINPROC, or DONEPROC with `DONE_RPCINBATCH`) before a trailing ENVCHANGE and a final DONE,
  assert the ENVCHANGE applied, and falsify with a `!has_more()` mutant. Where a consumer also
  treats `DONE_MORE` as a statement boundary inside one RPC, add the combined
  `DONE_MORE | DONE_RPCINBATCH` status, both ending a row set and at the top level, assert that the
  next RPC is accounted separately, and falsify by deleting the `DONE_RPCINBATCH` check.
- Routing a token that a special-case path used to consume (such as a row set's ending DONE)
  back through the shared token arms gives it every side effect of those arms: row counts, error
  rejection, message filing. *Audit question:* which effects of the shared arms did the special
  path skip, and are they listed as behavior changes? *Required test shape:* per DONE kind the
  path can see, one case per newly applied effect (for counts, a counted DML token and an
  uncounted SELECT control), falsified by restoring the special-case skip.
- A response consumer treats a DONE-family token as failed when it carries `DONE_ERROR` **or**
  `DONE_SRVERROR` (MS-TDS 2.2.7.6: SRVERROR is sent in place of ERROR for a severe error).
  `DoneToken::has_error()` covers both; never test `DoneStatus::ERROR` alone. A helper that
  consumes a DONE returns the token (or its error flags) to its caller, never a reduced value
  such as "batch ended", or the caller cannot apply the failure check. *Audit question:*
  can a severe-error DONE with no ERROR token complete the request as success? Audit every site
  that consumes a DONE-family token, not only `has_error()` callers, and in every read mode: a
  checker that runs only in one mode (for example only while per-row state is retained) leaves
  the other modes' DONE arms unchecked. A caller of a shared drain helper that decides success
  from collected ERROR tokens alone is such a site: the helper must report the error flags and
  that caller must reject a flagged DONE with no ERROR token. *Required test
  shape:* drive each error flag, alone and after a `DONE_MORE`, with no ERROR token, assert the
  exact failure, and falsify with an ERROR-only mutant; repeat with the DONE ending a row-returning
  result set when the path drains one, and repeat per read mode for each DONE kind the mode
  consumes standalone (DONEINPROC as well as DONEPROC/DONE).
- A DONE-family token carrying `DONE_SRVERROR` retires the connection on every token-reading path,
  even after a non-fatal ERROR token explained it (MS-TDS 2.2.7.6; see
  `docs/protocols/spec-ambiguities.md`). On a multiplexed transport, both a fatal ERROR
  (`severity >= 20`) and `DONE_SRVERROR` break the shared physical connection (retiring sibling
  sessions immediately, even after end-of-message or peer session close), including across parsed
  cancellation drains (published as each fatal token is consumed, before the next `.await`, and
  surviving token-retention overflow), unparsed settlement/discard of an unread complete response
  (framed in the read buffer or still queued behind peer `FIN`), skipped unread packet tails before
  EOM, and teardown. *Audit question:* can any parsed reader, cancellation drain (including when
  stalled, dropped, or closed by peer FIN before `DONE_ATTN`), unparsed settlement/discard path
  (including unframed packets queued behind peer `FIN`), or teardown consume, defer, overflow, or
  drop a fatal ERROR / severe-error DONE and leave the session or shared sibling handles alive?
  *Required test shape:* per reader, cancellation drain (including overflow, `DONE`/`DONEPROC`/
  `DONEINPROC`, fatal-prefix → `Pending`/drop, and fatal-prefix → peer `FIN` without `DONE_ATTN`),
  and settlement/teardown path, drive a fatal ERROR and a severity-16 ERROR + `DONE_SRVERROR`
  (including split across a skipped unread packet tail, queued unframed behind peer `FIN`, and
  inside unread EOM / retained cancellation buffers) asserting local death and sibling failure,
  paired with `DONE_ERROR` controls asserting liveness and sibling survival; for an incremental
  packet scanner, also pin every header-split offset (`1..8`), non-final sentinel-shaped tails,
  multi-message tail resets, and short/empty-continuation headers.
- Any connection-scoped metadata field added to a transport (negotiated settings, server SPID,
  protocol capabilities) must flow through its multiplexed session template into both live and
  parked sibling transports rather than zero-initializing per session. *Audit question:* when a
  new connection-scoped field is added to the transport struct (or arrives by merge), does the
  session template capture it and do live and parked transports publish it before their first
  packet arrives? *Required test shape:* assert round-trip preservation and immediate observation
  on both live and parked template-built transports before any packet is read, and falsify by
  zero-initializing the field in the shared constructor.
- A request that fails with response tokens still unread drops the stream
  (`abort_transport`), not just the dead flag: some requests send without checking liveness and
  would read the leftover tokens as their own reply. A bare `mark_known_dead()` is correct only
  where the reader goes on to the response end or the wire is already in sync (DONE_ATTN). A
  rejection that leaves tokens unread after a protocol mismatch (a desync, not a lost transport)
  drops the stream through `retire_after_failed_drain` with its `ProtocolError`, not a bare
  `abort_transport()`, so session recovery is disarmed too: a later close or drain that meets the
  dropped stream fails with `ConnectionClosed`, which reads as transport loss and leaves recovery
  armed. At the DONE that ended the response the wire is in sync, so nothing on the wire decides
  the outcome: keep the site's existing retirement and recovery policy rather than inferring one
  from the response boundary. For example, a prepared batch drops the stream and leaves recovery
  as it was, a statement's DONE validation in Abort mode keeps the connection for a terminal
  `DONE_ERROR` (`DONE_SRVERROR` and Continue mode retire it on other grounds), and a
  transaction-manager drain retires and disarms. The test arms recovery and covers both sides:
  disarmed right after a rejection that leaves tokens unread and after any cleanup call, and the
  site's own policy after a terminal one. Vary the DONE kind and each continuation bit on every
  read path, rows included, and assert recovery per `BatchErrorMode` where the modes retire
  differently.
  Assert it in a leg with no internal cleanup after the site, because a cleanup path that retires
  on its own masks a missing disarm.
  *Audit question:* does every early return that stops mid-response abort the transport — new
  ones, pre-existing ones (list every `mark_known_dead()` caller that returns before the terminal
  DONE, including protocol-state checks such as count mismatches and an unacknowledged reset,
  and every place the transport sets `known_dead` itself, such as an interrupted read or
  ATTENTION send that never reached DONE_ATTN), and rejections made newly reachable
  by widening a shared predicate such as `has_error()`? Find them by listing every caller of the
  widened predicate, shared validation helpers included, not only the reject sites the change
  adds. Does it judge "response ended" from the
  token kind and `ends_response()` (DONEINPROC never ends one; neither do MORE or RPC_IN_BATCH),
  not from MORE alone? A loop that exits when MORE is clear has not reached the response end, so
  any rejection after it needs the same check. *Required test shape:* over a real duplex
  transport, leave a trailing DONE after the rejection, then assert a follow-up send that skips
  the liveness check fails with `ConnectionClosed` (or, where the consumer reads to the response
  end before rejecting, reads its own reply); cover a leading DONE with MORE, a DONEINPROC
  with MORE clear, and DONE/DONEPROC with RPC_IN_BATCH; falsify with a dead-flag-only mutant.
  Pin both halves of the gate: add the leading-DONE-with-MORE row to every matrix at each reject
  site, and a control where the rejected DONE ends the response and asserts that site's existing
  outcome, so neither an RPC_IN_BATCH-only gate nor an unconditional abort survives. Where unread
  tokens were the only reason to retire, that outcome is a usable connection. Converting a
  pre-existing dead-flag return re-derives its gate rather than keeping it: a MORE-only gate there
  aborts a response that already ended, so switch it to `ends_response()` and give that site the
  terminal control too. A site whose error later reaches `retire_after_failed_drain` or
  `close_query()` survives the dead-flag mutant alone: read the peer to EOF right after the
  rejection, before any cleanup, so each site discriminates on its own. That isolates the site
  only when no cleanup runs inside the call after it: an entry point that retires the connection
  before returning (an `advance_*` that calls an abandon helper, or any `BatchErrorMode::Continue`
  read, whose `end_walk_on_read_error` retires on every non-SQL error) pins the public outcome
  only, so reach the site through a path without internal cleanup (an Abort-mode read), or drive
  it directly, and say in the test which legs isolate which sites. Every leg that claims a site,
  not only those whose follow-up would mask it, reads the peer to EOF before the follow-up. A
  follow-up refused as
  busy proves only the busy guard: when the rejection leaves the batch open, call
  `close_query()` first, as a caller would. A reuse control sends the follow-up's reply only
  after the peer reads the follow-up request as a whole message and asserts it is that request
  (packet type and request body; reading "some bytes" lets a stray message take the reply),
  never preloaded with the first response, and puts
  a token only that reply carries (a distinctive INFO) before its DONE, asserting the client
  received it: a success status alone is satisfied by any leftover DONE, DONE_ATTN included. An
  interruption has several failure arms that each set the dead flag on their own (the read
  starts on a transport already known dead and sends no ATTENTION; the read never finishes; it
  finishes but DONE_ATTN never arrives; the drain toward DONE_ATTN fails on a bad token; the
  ATTENTION write stalls; the ATTENTION write fails); a silent peer on a live transport reaches
  only the second, so give the matrix a leg per arm (a transport marked dead first, asserting
  nothing was sent; a peer that completes the read then withholds DONE_ATTN; one that answers
  ATTENTION with an undecodable token; a peer that never drains the ATTENTION; a peer dropped
  before the write, asserting the transport's stream is gone since EOF cannot be observed) and
  falsify each arm's abort on its own. Bound every awaited client call and every
  peer-task join in these tests with a timeout whose message names the regression, so a reader
  that runs past the response end, or a client that neither writes nor closes, fails instead of
  hanging. A test adapted from a template whose peer never ends (it parks on a pending future)
  gains a join without the bound, so before pushing, grep the diff for a spawned task's handle
  awaited outside a timeout (`.await.unwrap()` on a `JoinHandle`) and falsify each new bound
  with a peer that never finishes. When a gate changes, rewrite the comment that explains
  it as one rule rather than appending a clause that contradicts the old one.
- Protocol errors and logs name a ROW, RETURNVALUE or RETURNSTATUS token by
  `TdsClient::token_variant_name`, never by Debug: not `{token:?}`, and not the payload a match
  arm binds, in either field form (`?return_status`, or `?other` when the catch-all can receive
  one) or format-string form (`"...: {:?}", return_status`), at any log level.
  Their Debug output carries application values. Server diagnostics (`?error_token`,
  `?info_token`, `?env_change`, `?done`) are outside this rule.
  *Audit question:* can a `ProtocolError`, `UsageError` or any tracing macro (`info!`/`debug!`
  included, and in drains that skip tokens) format a ROW, RETURNVALUE or RETURNSTATUS value?
  Sweep every match arm that binds one of these tokens, not a text pattern: a grep for one
  formatting form misses the other.
  *Required test shape:* drive the path with a distinctive token value of each value-bearing kind
  the arm accepts (for a catch-all, every one of ROW, RETURNVALUE and RETURNSTATUS that has no
  dedicated arm before it, not only the kinds that prompted the fix), capture logs at `debug`,
  assert the returned error's full message (exact equality, not a prefix match) and that the log
  names the variant without the value, on every exit that logs the failure (including a warning
  that reports it after collected server ERRORs). When a merge widens this rule, re-run the
  sweep over the merged branch's own tests.
- When tightening a shared authentication fixture, enumerate its existing consumers, including
  ignored end-to-end tests selected by CI. Verify positive explicit-target tests still name a
  registered principal and retain wrong-target rejection; token-only tests do not cover login.
- Validate with `.\scripts\bclippy.ps1` / `./scripts/bclippy.sh` (runs the production-config
  `cargo clippy --frozen -p mssql-tds --lib -- -D warnings` pass before workspace `cargo bclippy`),
  `cargo bfmt`, and `cargo nextest run -p mssql-tds` / `cargo btest` (never bare `cargo test`).
- In a dark-launched (`#[allow(dead_code)]`) protocol module or multi-state machine, unit-test
  every `pub(crate)` / `test-util` helper and every intermediate-state bookkeeping update (such as
  sequence/window tracking across multiple ignored frames and accepted control packets during
  closing states) in the PR that introduces it, falsified by dropping each bookkeeping line and
  mutating comparison boundaries. When a resource-refund or cleanup helper is called at multiple
  state-transition sites, deleting an earlier call site can be masked by a later close, drain, or
  `Drop` fallback — ask whether deleting each individual call site fails a test immediately after
  that transition, test both empty-queue and non-empty-queue preconditions, and falsify every call
  site independently. When an adaptive transition also updates derived limits (such as a byte
  budget or ACK threshold alongside a grown window), exercise it at maximum frame size across the
  full new limit — not only small payloads that stay under the base limit — and falsify by
  dropping each derived-field update.
- Can teardown detach a session before deciding whether to retire its shared connection?
  Exercise close, abort, owner drop and failure independently with active and idle sessions.
  Check shared retirement before fallback cleanup, not just cached liveness: a failed connection
  can still be eligible for recovery. Check what the peer receives on a live connection and
  remove each pre-detach guard separately to prove its test fails.
- Enforce identical lifecycle guards on every wait, park, or eligibility predicate paired with a
  lifecycle-gated action: if an action predicate rejects closing or terminal states, a paired
  wait/park predicate that omits those guards lets a caller wake once on close or peer
  termination and park indefinitely. *Audit question:* does every readiness or wait predicate
  return `false` in every closing and terminal state where its paired action can never succeed?
  *Required test shape:* drive a baseline eligible/spent session through real local-first and
  peer-first close transitions, assert both predicates return `false` in every non-open state,
  and falsify by dropping each lifecycle guard independently.
