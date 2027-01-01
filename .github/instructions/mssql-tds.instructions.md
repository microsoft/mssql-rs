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
- Match every token variant's parsed payload side in downstream state-machine consumers: when a
  token parser populates old-value vs. new-value (or either-side dual-layout) fields depending on
  the subtype, every consumer must read the exact side the parser produces for each subtype rather
  than assuming one side uniformly. *Audit question:* do state-machine tests feed real token-parser
  outputs for every subtype and dual-side wire layout rather than hand-constructed tuples?
  *Required test shape:* parse fixed-byte wire tokens through the real token parser for every
  subtype and layout (matching and stale descriptors, plus wrong-side controls for fixed-side
  subtypes) and assert the consumer's transition on each, falsified by dropping each subtype's
  side branch.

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
- Apply the same compile-time field-exhaustiveness rule to every `restore*` and `adopt*` helper of
  a pooled or reused struct (sweeping every touched `restore*`/`adopt*` method in the diff
  alongside `clear*`/`reset*` before pushing, matching `.github/skills/code-review/SKILL.md`).
- Release transient per-session receive arenas inside the reusable-session cache's own admission
  preparation helper rather than relying on higher-level check-in wrappers to remember before
  caching (especially when carving a cache layer ahead of its callers). *Audit question:* after a
  session consumes arena-allocating payloads and is admitted through every cache push entry point,
  do its transient receive arenas drop back to zero capacity while intentionally reused reader
  buffers stay bounded? *Required test shape:* feed a non-boundary number of arena-allocating
  frames on every cache push entry point, assert non-zero receive-arena capacity before admission
  and zero capacity after admission, and falsify by removing the release call.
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
- Keep layered post-commit dispatch hooks idempotent on per-send refusal tracking, linearize
  irreversible peer-close refusals under the session lock, and retain the tracking handle across
  stream detach: when a transport records queued-send refusal tracking on enqueue and a higher-layer
  framing writer invokes a post-commit hook on normal exit, drop, local cancel, or local timeout,
  that hook must not erase the same send's refusal tracker; once peer close makes an unstamped
  queued send impossible, transition pending tracking to refused under the session lock (leaving
  already-stamped sends intact), and keep the tracking handle alive across transport detach so
  post-detach queries still observe late refusals. Never collapse an indeterminate `Pending`
  queued-send tracking state into a destructive boolean at request-boundary or response-token
  verification sites: return `None` without consuming the arm or tracking handle until the driver
  definitively stamps, refuses, or drains the command unstamped (so early re-entry neither drops
  the arm for a later-refused start nor double-arms a start that still stamps). *Audit question:*
  can a framing writer's post-commit hook wipe transport refusal tracking, can teardown or
  dispatch inspection run after peer close (or detach) before a blocked background driver reaches
  the queued frame, or can early client re-entry or stale-token reading consume a still-`Pending`
  reset tracker before the driver stamps or refuses it?
  *Required test shape:* drive queued frames through the real framing writer across external drop,
  local cancel, and local timeout, run teardown, settlement, and direct inspection both before a
  blocked sibling drains and across live post-detach driver drain (paired with stamped-then-close
  and fatal-plus-close controls), and drive end-to-end client re-entry and stale-token reading
  while the queued reset is still `Pending` behind a blocked sibling write (covering both refused
  retry carrying the reset bit and written retry omitting a duplicate reset bit), asserting zero
  spurious wire bytes and exact dispatch state, falsified per reconciliation, linearization, and
  `Pending`-preservation site.
- Capture pre-stamp inbound classification under the session lock at dequeue time and advance a
  dequeued-payload epoch so queued drained-start requests are refused even after the reader drains
  the queue, and never clear outbound response-owed/response-done bookkeeping or run reset-ack
  verification (in any reset phase, including both `Armed` and `AwaitingAck`, or clearing an armed
  reset on a stale `ResetConnection` `ENVCHANGE`) against a pre-stamp inbound packet (enforcing
  cleanliness on every session-cache admission path): re-checking live `reserved_sends` only at
  framing or token-consumption time races a background driver that stamps the queued frame between
  dequeue and framing, between framing and token consumption, or between halves of a split stale
  reply — clearing `response_owed`, falsely certifying the session clean for cache admission,
  clearing an armed reset, or triggering a false unacknowledged-reset failure on the stale token.
  *Audit question:* can a queued outbound frame stamp after stale inbound bytes are dequeued
  (single-frame, multi-packet, coalesced two-packet frame, or split across reads, before framing
  or before token consumption) and then let that stale EOM/DONE/ROW/`ENVCHANGE 18` clear
  `response_owed`, mark `response_done`, admit the session to cache, clear `Armed`, or fail reset
  verification in `AwaitingAck`? *Required test shape:* queue a dropped outbound frame (both
  `require_drained` starts with/without reset and non-`require_drained` continuations) behind a
  blocked sibling write, cover (1) split stale replies whose second piece arrives after the sibling
  drains, (2) stamping between dequeue and framing, (3) stamping between framing and token
  consumption, (4) `INFO` → pre-stamp `DONE`/`ROW` in `AwaitingAck` and stale `ENVCHANGE 18` while
  `Armed`, and (5) multi-packet `message_pre_stamp` (across `reset_reader`), coalesced two-packet
  `extra_bytes` carry, `ATTENTION` acknowledgement clearing, and parsed `ATTENTION`-drain replay
  preserving per-token pre-stamp origin across retained stale `DONE`/`ENVCHANGE 18` tokens (paired
  with post-stamp `DONE` and `ENVCHANGE 18` replay controls), asserting refused drained starts
  write zero bytes, `response_owed` and `!is_smp_clean` hold, every cache push entry point rejects
  before settlement without clearing tracking, and reset verification neither clears an armed reset
  nor falsely condemns the connection, falsifying the dequeued-payload epoch and each pre-stamp
  guard independently.
- Enforce sub-millisecond deadlines on every poll of a deadline-bounded async wait: Tokio's
  millisecond timer wheel rounds `sleep_until` deadlines up and elapsed ticks down, so a biased
  `select!` polling `sleep_until` ahead of work can still poll a ready or re-polled future past
  expiry within the same millisecond tick. Check cancellation first, check
  `Instant::now() >= deadline` on *every* poll before polling the inner future, and still poll the
  timer future to register wakeups. *Audit question:* can a ready or re-polled wait execute after
  its deadline expires at a fractional-millisecond offset? *Required test shape:* under paused
  time advanced to a fractional millisecond (such as `+500µs`), test both an already-expired ready
  future and a future returning `Pending` then re-polled after crossing a sub-millisecond deadline,
  asserting timeout with zero post-expiry polls of the inner future, falsified by removing the
  per-poll clock check.
- Coordinate concurrent carrier-guard and child-disposal teardowns atomically under the strict
  `lifecycle -> phase` lock order — claiming `InProgress` at entry of both `checkin_client` and
  `TdsClient::drop` *before* `classify_for_mars_cache()` and keeping `phase` locked across the
  `ResetPhase::InFlight -> Armed` write — across **both** interleavings (disposal-first *and*
  guard-first, including late disposal claims while blocked on `lifecycle` and between the `phase`
  check and `Armed` write) with unwind-safe RAII fail-closed guards; classify each disposed client
  strictly once (never re-classifying across transient I/O-cell contention and stranding
  `InFlight`); never forget a positive `Some(true)` `io.rx` probe across disposal/check-in
  boundaries (revalidating under a later lock such as `lifecycle` or `session_cache` is valid only
  if inner push — including grown-session evictions — returns a typed outcome carrying any
  positive `Some(true)` probe or transport fatal-scanner history straight to retirement, and
  `finish_cache_push` reconciles dirty `Dispose` skipped-response invalidation and active-txn /
  unscannable / unsettled / dead-mux retirement *under the existing `lifecycle` lock* before
  releasing it — publishing `BrokenUnrecoverable`, clearing the cache, and setting a
  lock-free/callback-free multiplexer stop gate — and `checkout_cached_or_open` serializes cache
  pop and new-`SYN` allocation with `lifecycle` so neither concurrent admission nor a pre-admitted
  sibling checkout can pop a newly installed cache replacement carrying a stale active transaction
  or open a fresh `SYN` on a known-bad mux (even while `finish_cache_push` is mid-reconciliation
  under `lifecycle`), while sharing a single clean-physically-dead no-skipped-response predicate
  gated on positive `terminal_rx_finalized` evidence (`terminal_rx_finalized &&
  !truncated_rx_on_failure && !has_unread_or_fatal_smp_data()`, remaining `false` while any
  in-flight read still holds `SmpReadCell` unfinalized so a complete in-flight `DATA` frame is
  never dropped into `BrokenIdle`, while also stopping buffered-frame dispatch in `poll_reads` /
  `read_held` once physical abort/death lands) across both rejected-cache disposal and child
  `classify_for_mars_cache`, and always upgrading `BrokenIdle -> BrokenUnrecoverable` inside
  `invalidate_skipped_response` so `awaits_recovery() && session_recovery_disabled()` is
  structurally impossible; retiring immediately on confirmed same-SID `Some(true)` prefixes across
  clean/no-send/cache-eviction and late under-`lifecycle`/`session_cache` push paths without
  over-retiring clean sessions on contended `None`, applying open-SID contended-`None` fail-closed
  uniformly across reverse drop, explicit settlement, child disposal, and rejected-cache disposal
  while never over-retiring contended `FinReceived` sessions or finalized clean dead transports,
  and synchronizing terminal failure publication directly with `SmpReadCell` ownership — rather
  than a separate `rx_non_empty` mirror — across polled EOF (including setting `peer_eof_observed`
  immediately at `eof_grace_cmds` yield so `MarsConnection` blocks `try_prepare_reset(false)` while
  preserving bounded half-close `Shutdown` grace), inline read/write EOF/errors,
  `Terminal::ShutDown`, `SmpDriver::drop`, and direct `abort`: stage the original `FatalSmpError`
  (first writer wins for plain `abort`, preserving `Io(ErrorKind)` / `Protocol` over generic
  `Closed`, while pre-publication `request_retire` on `!dead` upgrades a staged error to `Retired`
  and late `request_retire` on `BrokenIdle` immediately invalidates `awaits_recovery()` /
  promotes `BrokenIdle -> BrokenUnrecoverable`) and flip a callback-free `failure_pending`
  stop gate *before* `io.stream.abort()`, before cell unlock on every terminal arm (`Failed`,
  `ShutDown`, `SmpDriver::drop`), and immediately when inline read/write sets `io.fatal`
  (finalizing `io.stopped = true`, `!io.rx.is_empty()`, and `terminal_rx_finalized` right inside
  `record_inline_fatal` under held `SmpIo`, keeping `io.fatal` ahead of `abort` in `poll_io`,
  setting `peer_eof_observed` at both polled EOF and shutdown-drain EOF and folding it into
  `is_stopping_or_dead()` while stopping `poll_next_cmd`/`try_next_cmd` at `eof_grace_cmds == 0`
  and still draining all commands in `drain_remaining_cmds`, gating external `open_session`,
  `send`/enqueue/inline write-and-flush loops, `probe_arrived`, `see_arrived`, and
  `SmpSession::is_dead` on `is_stopping_or_dead()` so staged errors and peer EOF reject new
  operations immediately while already-queued frames stay consumable and empty-queue readers on
  inline `io.fatal` await `SmpDriver`'s publication turn — noting that `request_abort` in driver
  teardown makes `mux.is_dead()` true ahead of `publish` — keeping `request_retire()` lock-free
  for `Drop` while linearizing `dead` and `retire_requested` in one `SeqCst` `AtomicU8` RMW
  (`fetch_or(LIFECYCLE_DEAD)`) under `fatal_error`'s mutex, packing `FAILURE_PENDING |
  TERMINAL_RX_FINALIZED | TRUNCATED_RX | PEER_EOF_OBSERVED` into one `AtomicU8` so `fatal_error`
  staging, stop-gate visibility, and RX finalization publish atomically together across inline
  `io.fatal`, polled EOF, shutdown-drain EOF, and driver teardown/drop, separating the normal
  write-path EOF fence (`poll_next_cmd`/`try_next_cmd` enforcing `eof_grace_cmds` across both
  `staged_cmds` and `cmd_rx` and counting only pre-EOF staged `Shutdown(true)`) from teardown
  control polling (`poll_teardown_cmds` polling `staged_cmds`/`cmd_rx` directly so ungraceful
  `shutdown(false)` escalation never hangs after peer half-close EOF), closing `cmd_rx` at the
  top of `drain_remaining_cmds` behind a strict leaf `cmd_gate` mutex synchronizing Tokio's
  two-phase `mpsc::send` against `close` + `try_recv`, using a bounded (`<= 8` frames/poll)
  stateful incremental SMP shutdown-discard scanner (`ShutdownRxDiscardScanner`) across
  `poll_drain_shutdown_reads` and `poll_teardown_cmds` so chunk-split headers preserve per-SID
  dirty refusal, complete control frames (`ACK`/`FIN`/0-byte `DATA`) do not falsely set
  `TRUNCATED_RX`, coalesced bursts never monopolize `SmpReadCell`, and uninspected suffixes fail
  closed, distinguishing `eof_uninspected_cmds` from `eof_grace_cmds` so a wedged writer never
  livelocks EOF publication on already-staged non-shutdown commands, failing closed on contended
  `SmpDriver::drop`, rechecking `is_stopping_or_dead()` inside the shared `read_would_block` ACK
  and on every `probe_arrived` / `see_arrived` return (including epoch hits), synchronizing
  outbound reset dispatch commitment (`CARRIER_OPEN -> CARRIER_DISPATCHED`) and
  `ResetCarrierGuard::drop` re-arm release (`CARRIER_OPEN -> CARRIER_RELEASED`) via one 100%
  lock-free `CarrierDispatchGate` (binding the queued `TrackedSendHandle` generation mechanically
  before `drop(core)` so `phase` stays a strict leaf lock, rejecting sealed carriers before credit
  waits and waking parked `send_window_notify` waiters outside locks, exempting clean
  `CARRIER_RELEASED` `refused_start_clean` orphan disposals from shared invalidation, and running
  general `on_enqueued` callbacks strictly outside `entry.core` and `SmpReadCell`), linearizing
  carrier re-arm against both `dispatch_frame` (`lifecycle -> entry.core`) and undispatched
  same-SID `io.rx` prefixes (`lifecycle -> SmpReadCell::try_lock_io_with_sink`) before releasing
  `lifecycle`, and rechecking `shared.is_dead()` under `entry.core` in `dispatch_frame` so post-death frames
  never enter `recv_queue` and always preserve `truncated_rx_on_failure` + `recv_payload_epoch`),
  claim `terminal_hook_deferred`, set `io.stopped = true`, snapshot `!io.rx().is_empty()`, and
  set `terminal_rx_finalized` strictly *under exclusive `SmpIo` ownership* (never swapping
  `deferred` unlocked on a stale pre-unlock snapshot and never bypassing `SmpIoGuard` with a raw
  guard in `SmpDriver::drop`), run the `ReleaseNotice` / `task_wanted` driver-wake handshake after
  *every* non-driver cell unlock (including `publish_terminal_hook`), recheck shared abort/death
  inside `SmpDriver::poll_loop` *after* acquiring `SmpReadCell`, at the top of `WriteState::Idle`
  (before graceful FIN fan-out, `poll_shutdown`, or command dequeue), inside FIN fan-out and every
  `stamp_cmd` arm (`SYN`/`DATA`/`ACK`/`FIN`) *under `entry.core.lock()`* (preserving
  `dirty_refusal` / `was_refused_dirty()` including same-SID `io.rx` prefix parity across
  `stamp_cmd`, `poll_teardown_cmds`, and `drain_remaining_cmds` via `terminal_rx`), unconditionally
  in `start_batch` (even when `coalesce_writes()` is false), and before every `poll_write`,
  `poll_flush`, and `poll_shutdown` (both driver and inline `write_frame_held`), pass a
  caller-owned `&mut DeferredFailureHook` sink declared *before* outer `MarsConnection` locks
  (`lifecycle`, `session_cache`) directly into `SmpIoGuard` (and into shared under-`lifecycle`
  reconciliation for both `finish_cache_push` and `checkout_cached_or_open` stale pops) so even a
  panic unwind inside `poll_read` or inner cache probes deposits the claimed hook and fires
  `on_physical_transport_failure` strictly *after* outer locks drop without self-deadlock, route
  every `MarsConnection` lifecycle reader through one `effective_lifecycle_locked` helper for late
  `request_retire`, track `synced_dequeue_epoch` + `scanner_sync_gen` on `MarsClientDisposition`
  against atomic `(recv_payload_epoch, recv_queue)` snapshots under `entry.core` so reverse-order
  `ResetCarrierGuard::drop` checks confirmed fatal/positive `io.rx` first, defers re-arm to child
  disposal across dequeue-to-mirror gaps (honoring `DisposalStage::Done` when child finishes first),
  and revalidates `fatal_inbound` + `scanner_sync_gen` inside `with_rearm_allowed` under
  `lifecycle -> phase`, and preserve failure-time disqualifiers (`active_requests > 0`,
  `ResetPhase::InFlight` including deferred `finish_disposal_and_rearm` /
  `finish_invalidation_and_rearm` while keeping `phase` a strict leaf lock, active `txn_state`,
  non-recoverable `shared_recovery`) whenever `mux.is_stopping_or_dead()` is already true while
  `lifecycle == Live`); maintain one continuous byte-0-aligned incremental fatal scanner gated on
  `TransportIo::Smp` (checking `TransportIo::Smp` first before touching `RowPauseState` or
  `NBCROW` bitmaps so non-MARS transports avoid row-end scanning, caching `active_row_wire_end_col`
  once per row — including `RowReadResult::PlpPaused` fresh-row starts — preserving
  `prefix_dropped` across coalesced EOM read-ahead packets,   calling `mark_connection_broken()` immediately on every fatal `rearm` match — including
  pre-latched `inbound_fatal_scanner.found` on entry — as well as parsed fatal tokens while
  exposing a retired partial TDS packet's already-buffered prefix using the verified cumulative
  `fatal_end_payload_pos` endpoint (preserving `ERROR(>=20)` tokens split across `P1` and partial
  `P2` without reparsing `P2` in isolation), and gating re-arm on the compaction-invariant payload
  stream coordinate accounted once inside `poll_new_tds_packet_with_budget` across every parsed
  and unparsed drain (`parser_pos < stop_payload_pos` using strict `<` so 1-byte zero-column
  `ROW`/`NBCROW` re-arms immediately, never overwriting live wire-tail post-EOM `prefix` when an
  early mid-buffer probe stops at `Inactive`, and stopping pending-tier probes immediately on
  `Inactive` via `feed_framed_prefix_until_inactive`) rather than buffer offsets or token-kind
  whitelists so compaction never stales state, raw-read `ROW` + `DONE(MORE)`, repeated
  `Discard`/withdrawal/`ATTENTION` retries, and `0xFFFF` `MsgText` mismatches always re-arm, and
  mixed streams such as leading-NULL `NBCROW`s, coalesced `!EOM` `ROW` packets, and single- or
  multi-packet packed `DONE + COLMETADATA` runs stay O(N) alongside homogeneous controls without
  `O(N^2)` rescanning, recognizing EOM `DONE_SRVERROR`, non-terminal `DONE_SRVERROR`, and
  structurally valid message-prefix class-20+ `ERROR` per `MS-TDS 2.2.7.10` across chunk splits,
  multi-RPC prefixes such as `RETURNSTATUS` `0x79`, `ENVCHANGE 0x0F` `PromoteTransaction` external
  `L_VARBYTE` framing per `MS-TDS 2.2.7.9`, buffer compactions, `ENVCHANGE 18` acknowledgements,
  and `ATTENTION` sends while stopping at `COLMETADATA`/`ROW`, re-arming
  `inbound_fatal_scanner.prefix` directly at every proven sync and async complete-token and
  wire-row-end exit — including `receive_token`, `consume_buffered_token`,
  `receive_data_classification`, `RowWritten`, all-NULL `NBCROW` cursor positioning and trailing
  bitmap-NULL wire-row completion via `wire_row_complete()`, and buffered/async last-column PLP
  `reached_end` — retiring the shared `[MC-SMP]` connection immediately via
  `mark_connection_broken()` and mirroring both parsed fatal latches (`note_smp_parsed_token` /
  `note_smp_buffered_control_token`) and re-armed prefix state into `carrier_disposition` whenever
  attached so reverse-order `ResetCarrierGuard::drop`, late post-`ATTENTION` `ERROR(20)`s,
  1-byte-progress (`0xAA`) or post-severity dropped reads, raw `receive_token` consumed
  `ERROR(20)`s, and `Drop`/`close`/`abort`/`settle_smp_session` exits all retire cleanly while
  stopping in O(1) on `0xD1`/`0xD2` `ROW`/`NBCROW` without scanning `pending_bytes`/`smp.pending`
  so raw `try_read_*` / dropped `read_row_column` never false-fire, enforcing it across unparsed
  `ATTENTION` drains on entry, partial-packet stalls, and complete packets without read-ahead tail
  reseeding, and gating `carrier_disposition` scanning strictly on attached reset carriers so
  ordinary children never misframe split binary continuations and validated withdrawals detach
  `carrier_disposition` in parity with `ENVCHANGE 18` ACK); scope stale-dirty refusal tracking per
  request start (`start_epoch` snapshotted before credit wait and `tracked_send_start_epoch` at
  enqueue, consulting the tracked handle's dirty bit on awaited `ConnectionClosed` refusals before
  clearing rollback state, and clearing stale-dirty history once a prior request verifies cleanly);
  treat zero-length `DATA` (`MC-SMP 2.2.5`) + `FIN` as zero skipped bytes consistently across
  refusal, cached disposal, `settle_smp_session` no-skip provenance, withdrawal, and idle EOF; and
  pause Tokio time (asserting positive window growth) in window-growth cache-eviction tests.
- Enforce monotonic tier ordering (`stream RX -> session queue/epoch`) on every two-tier inbound
  cleanliness check, serialize EOF cutoffs and command-queue deadline/cancel checks under the
  queue's leaf gate (rechecking deadline, cancellation, and liveness after acquiring the gate and
  deriving all EOF grace counts from a single snapshot while keeping ungraceful teardown
  escalation open), latch shared dirty-RX state before discarding non-empty or malformed shutdown
  frames and fail closed on unresolved partial headers/payloads across `Pending` yields, defer
  inconclusive busy-cell RX checks for clean losing orphans and transient reset barriers via a
  `SeqCst` Dekker release callback on the stream cell (so empty contention never aborts sibling
  transactions or strands reset admission while real same-SID prefixes still retire on release),
  revalidate post-disposal and deferred-finisher handoffs against recorded reconciled epochs
  (catching post-cache fatal arrivals without over-retiring already-reconciled non-fatal bytes),
  and expose stalled partial packets on `Pending` once the cumulative fatal endpoint is complete.
  *Audit question:* can bytes transfer monotonically between RX and queue tiers unseen, can
  gate-lock contention push an expired/cancelled/post-EOF command, can discarding a frame or
  holding a partial header across `Pending` lose dirty-RX evidence across non-EOF exits, can
  transient cell contention falsely retire or strand clean work, or can post-disposal/stalled
  partial-packet fatal frames bypass revalidation? *Required test shape:* force cross-tier
  `RX -> queue` transfer between checks, gate-lock contention past deadline/cancel and post-EOF
  `FIN`/`Shutdown(true)` vs `Shutdown(false)`, `DATA`/malformed/partial-header `-> Pending ->`
  read-error/completion/abort/drop exits vs complete control frames, busy empty vs dirty cell
  across orphan disposal and reset handoff, reconciled non-fatal vs post-cache fatal
  `DisposalFinished` and deferred-finisher arrivals, and stalled separate-frame partial-packet
  fatal `Pending` vs incomplete/non-fatal controls, falsifying every guard.
- Scope every deferred finisher, cache admission, and release-callback check to a monotonic
  per-checkout ownership generation (completing disposal atomically inside the same lifecycle lock
  that publishes a reusable session to the cache so a subsequent checkout cannot be blamed on an
  earlier finisher); capture pre-classification payload watermarks *before* running classification
  and snapshot scanned epochs under the same queue lock (never sampling baseline epochs after
  classification or after a scan); keep reversible partial-frame state under the stream cell and
  apply the same bounded partial-header classification policy when graceful shutdown finishes
  `Ready` on its first poll as on `Pending` yields; route every stream-cell holder through one
  shared RAII guard whose post-unlock `SeqCst` Dekker loop rechecks *both* deferred terminal hooks
  and deferred RX verifiers; revalidate monotonic `stream RX -> session queue` state under the
  lifecycle lock inside every deferred clean callback before releasing a reset barrier, compare
  deferred verifiers against reconciled epoch baselines rather than unconditional queue
  non-emptiness, independently enforce busy-RX verification after non-fatal queue reconciliation
  and across child-first busy drops (retaining a strong session handle and pending-verification
  fence until the cell unlocks while preserving finalized-clean idle recovery on weak-cell misses);
  claim outbound dispatch commitment strictly under the command-queue gate *after* liveness,
  cancellation, and deadline checks; forward precommit deadline and cancellation to normal packet
  sends while keeping the postcommit driver write-stall watchdog strictly disabled for ordinary
  query timeouts; clear registered read-wait demand before any early partial-fatal return; and
  distinguish live post-EOF graceful-shutdown rejection from already-dead idempotence. *Audit
  question:* can a stale finisher misattribute a re-checked-out session's traffic, can arrivals
  between classification and epoch capture or after a non-fatal scan hide behind stale baselines,
  can a direct abort or immediate `Ready` shutdown miss a partial header, can a raw cell lock or
  early return strand a concurrent terminal hook or second verifier, can a deferred clean callback
  publish before under-lifecycle revalidation or over-retire equal-epoch reconciled bytes, can
  child-first busy disposal drop its session handle and skip verification or clobber finalized-clean
  idle recovery on a weak-cell miss, can an uncommitted send claim dispatch before the command gate
  or drop precommit deadline/cancel on normal sends, or can early fatal exposure or post-EOF
  graceful shutdown leak read-wait demand or return `Ok` before death? *Required test shape:*
  deterministic hook-synchronized tests covering same-session re-checkout across paused cache push
  (with and without transactions), post-classification and post-scan arrivals, 4-byte `DATA` vs
  split `FIN` direct abort, immediate `Ready` vs `Pending` 2/4-byte shutdown refusal parity,
  late driver drop and second verifier during held verifier guard, post-unlock fatal arrival before
  callback lifecycle lock, equal-epoch non-fatal vs new fatal deferred verification, busy cell after
  non-fatal queue advance, child-first busy drop (same-session prefix, empty, unrelated session),
  weak-cell miss after finalized-clean vs dirty exit, pre-gate arrival sync with real carrier guard
  rejection, normal packet-writer inline/queued precommit timeout/cancel plus `deadline: None`
  postcommit handover, early partial-fatal zero-read-waiter check before handle drop, and post-EOF
  pre-dead graceful shutdown `Err` vs post-dead idempotent `Ok`, falsifying each guard independently.
- Keep deferred RX-verifier revalidation non-recursive and immune to driver-demand stalls by
  revalidating with a direct non-I/O stream-cell probe (that inspects a free cell even while driver
  demand is set, still waking the driver on unlock) and an iterative retry loop rather than
  synchronously recursing through a `task_wanted`-yielding probe; keep writer-supplied deadline and
  cancellation checks strictly precommit-only inside the multiplexed transport so the framing
  writer always accounts committed end-of-message packets before reporting local cancellation or
  timeout (routing committed cancellations to `ATTENTION` rather than withdrawal); route explicit
  refusal settlement and invalidation completion through the same `rx_verification_pending` fence
  (reserving withdrawal-release shortcuts strictly for validated withdrawals) and gate every
  verifier callback on a monotonic active-verifier generation token so superseded pre-disposal
  callbacks never abort reconciled non-fatal sessions or live siblings; scan detached/ordinary
  checkouts with the transport's authoritative fatal scanner (and verified cache boundaries with a
  fresh byte-zero scanner), never certifying unscanned `in_flight` epochs, never double-incrementing
  environment version on a single dirty cache rejection, keeping pending-verification cached
  sessions hidden from cache pop until resolved, and revalidating monotonically against the exact
  scanned epoch right before releasing deferred re-arms; apply the bounded partial-header scanner on
  failed active graceful-teardown writes/flushes just as on immediate `Ready` shutdown; and make
  already-dead graceful shutdown idempotent before driver repoll closes the command gate. *Audit
  question:* can driver demand cause synchronous verifier recursion on a parked runtime, can a
  post-commit local cancel inside the transport skip end-of-message accounting and trigger
  withdrawal over an owed response, can refusal settlement or invalidation completion bypass pending
  RX verification, can an unmirrored ordinary checkout skip fatal scanning or a stale verifier abort
  a reconciled session, can a pending-verification cached session be popped ahead of its verifier,
  can a post-scan fatal frame slip past deferred re-arm publication, can a failed initial teardown
  write skip bounded partial-header scanning, or can already-dead graceful shutdown fail before
  command-gate closure? *Required test shape:* parked-runtime real driver-demand failure with zero
  runtime turns (clean + dirty prefix), inline flush-cancel and queued post-enqueue cancel asserting
  end-of-message accounting and `ATTENTION` settlement, refusal settlement and invalidation
  completion while RX verification is pending (prefix + empty), ordinary consumed-reply checkout
  with late fatal vs non-fatal before next checkout, mid-unlock cache pop against pending
  verification, superseded stale verifier after reconciled non-fatal check-in vs fatal control,
  single-increment dirty cache rejection, post-scan seq-2 fatal pause on both direct and cache
  finishers, failed initial `FIN` write/flush with 2/4-byte and `FIN` controls, pre-repoll
  already-dead graceful shutdown `Ok`, and controlled paused-clock contention tests (never
  wall-clock deadlines started before thread spawn), falsifying every guard independently.
- Register pending-verification cache fences under the lifecycle lock keyed by exact session
  instance and checkout generation at *every* verifier registration site — both disposal finishers
  and guard rollback after a free-cell check-in — so an unverified cached session can never be
  popped and have its checkout generation bumped ahead of its deferred verifier callback. *Audit
  question:* if a clean session is cached with a free stream cell and its reset guard later rolls
  back on a held cell, does the cache pop filter still fence that exact session instance?
  *Required test shape:* cross both held-through-check-in and free-then-held guard rollback with
  a raw mid-unlock cache checkout, asserting fresh-session bypass, one bounded reset claim, and
  idle-wait completion, falsifying the rollback fence independently. Likewise capture reconciled
  epochs inside the same session-core lock as rejected-cache fatal scanning (never re-reading
  epochs after waiting on outer shared-environment locks), so a fatal frame arriving mid-reconcile
  cannot be marked inspected and wake siblings before fallback entry drop. On cache replacement,
  tag reconciled epochs with exact session-instance identity (never importing an evicted session's
  epochs into the replacement) and collect deferred drops in a list so both an evicted entry and a
  late-dirty replacement are removed under `lifecycle` and dropped outside it. Prefer the saved
  transport fatal scanner whenever a disposal finisher scans late queue frames (even after an ACK
  detaches and clears the carrier mirror at matching dequeue epochs), and keep standalone
  `send_until` postcommit-interruptible while opting out only under `PacketWriter`. Route every
  busy-cell orphan deferral through the single versioned disposal finisher rather than registering
  an unversioned pre-finisher callback that can falsely condemn a later reconciled epoch.
- On every rejected, evicted, or stale-popped cache-entry reconciliation under `lifecycle`,
  re-scan before waiting on shared environment locks whenever a frame landed between the initial
  scan and settlement classification (preventing both missed late fatal frames and double
  environment-version invalidation on a single rejection), and monotonically revalidate that
  outgoing entry's own stream RX then epochs *after* shared-environment waits before releasing
  `lifecycle` so late fatal evidence retires before unlock rather than letting siblings proceed
  until fallback drop. Publish the lock-free multiplexer stop gate and terminal `generation = 0`
  strictly *before* exposing `Done` or acquiring `session_cache` on every fatal retirement so
  lock-free `is_dead()` and already-built sibling writes are blocked even while `session_cache` is
  contended. Exclude pending-verification cached entries from cache eviction/replacement as well as
  `pop()` (rejecting admission when no non-pending victim exists) and let the entry's own verifier
  reconcile non-fatal late payloads via its authoritative transport scanner while preserving any
  deferred reset handoff. *Audit question:* can a frame arriving between scan and settlement or
  during shared-environment lock wait on an evicted/raw-pushed/stale-popped entry double-invalidate
  or escape until fallback drop, can holding `session_cache` across fatal disposal expose `Done`
  before `generation = 0` and the multiplexer stop gate block `is_dead()` and sibling writes, or
  can full-cache replacement evict a pending-verification entry whose stale callback later aborts a
  reconciled connection? *Required test shape:* paused-clock deterministic tests retaining the peer
  stream through all assertions and pausing before fallback drop across replacement eviction, raw
  push, stale pop, and between-scan-and-settlement injection; fatal disposal with `session_cache`
  held verifying lock-free `is_dead()` and zero sibling wire bytes before releasing `session_cache`;
  and full-cache grown check-in against a paused pending-verification entry crossing class-16
  survival (single invalidation + sibling reuse) against fatal refusal, falsifying each guard.
- Bound standalone deadline-limited send futures (`send_until` / `send_smp_until`) with exact
  per-poll `Instant::now() >= deadline` checks before polling inner completion channels and after
  synchronous inline completions (never `timeout_at`, which polls a ready channel ahead of expiry),
  preserving already-committed send facts (`smp_response_owed`) and keeping `PacketWriter`'s
  separate precommit-only accounting path isolated. *Audit question:* can a standalone timed send
  return `Ok(())` when an inline flush completes past its deadline or when a queued completion is
  already ready on an expired poll? *Required test shape:* paused-clock late-finishing inline flush
  and ready-on-expired-poll queued completion (including sub-millisecond expiry) asserting
  `TimeoutError` and preserved committed-send facts while keeping `PacketWriter` unaffected,
  falsifying both checks independently.
- Publish verified scanned epochs atomically under the disposition lock when a deferred verifier
  reconciles a cached non-fatal entry and clears `rx_verification_pending` (so a subsequent
  carrier-guard drop never double-invalidates the same frame while still retiring on fresh fatal
  arrivals); publish the lock-free multiplexer write-stop gate strictly *before* publishing terminal
  `generation = 0` at every live-mux retirement site (including cache-push `Retire` and
  carrier-guard retirement) so `is_dead()` is never visible while an already-built sibling can
  still write; use `rx_probe_is_unscannable` (not strict `Some(false)`) and direct non-I/O
  stream-cell probes (`probe_rx_payload_direct_into` / `mux_rx_holds_payload_direct_into`) on
  post-wait and deferred-verifier checks so scannable `FinReceived` closes and free cells with
  `task_wanted` set never falsely abort, while genuine open-SID empty-cell contention re-defers
  fenced outside locks; route initially dirty raw `checkin_session` calls through locked
  reconciliation and revalidate both evicted `A` and admitted replacement `B` under `lifecycle`;
  and keep `await_write = false` enqueue-only success consistent across inline, handed-over, and
  queued paths. *Audit question:* can a carrier guard drop after verifier reconciliation double-bump
  environment version, can `generation = 0` appear ahead of `request_abort_lock_free()` while
  `multiplexer` is contended, can a second empty-cell hold or `task_wanted` on a free cell abort a
  scannable `FinReceived`/non-fatal session, can raw `checkin_session` bypass post-wait
  revalidation on either dirty `A` or replacing `B`, or can `await_write = false` diverge across
  inline vs. queued paths? *Required test shape:* reset-carrier check-in with held cell + class-16 +
  guard drop after verifier vs. fresh fatal; holding `mars.multiplexer` across cache-push `Retire`
  and guard retirement asserting zero sibling wire bytes once `is_dead()` flips; second empty-cell
  hold before and after scan for class-16+`FIN`, open class-16, and fatal; raw `checkin_session`
  dirty-`A` prefix-during-`shared_env` and replacing-`B` fatal/prefix/class-16; parked-runtime
  `task_wanted` free-cell post-wait check without a runtime turn; and `await_write = false` across
  inline, handed-over, and queued callbacks crossing expiry, falsifying every guard independently.
- Restrict clean-verifier cache eviction strictly to entries explicitly marked by an earlier
  already-invalidated re-deferral (`redefer_evict_epochs`), monotonically revalidating RX then
  epochs before discarding (routing fresh frames back into locked reconciliation and never
  detaching an unscanned entry on a first-pass clean verifier); scan queued data and active
  transactions *before* re-deferring on an occupied cell so conclusive fatal or active-txn evidence
  retires immediately while the second hold is still active; preserve exact epoch baselines on
  every outgoing `Drop` entry (including initially clean evictees) and revalidate all `Drop`
  entries after any replacement `shared_env` wait before exposing `Done` or unlocking `lifecycle`;
  install the same versioned exact-instance `pending_rx` fence and unlocked verifier on
  unscannable raw admissions as on client pushes; wake both idle and reset waiters when retiring
  lifecycle on an already-stopping graceful shutdown (`RetireWithoutAbort`) without calling
  `mux.abort()`, as well as on carrier-guard final-recheck retirement when a held stream cell defers
  the physical failure hook; and retry inconclusive (`Some(None)`) pre-probes via the direct non-I/O probe
  under `lifecycle` so free cells with `task_wanted = true` never falsely retire dirty raw
  check-ins or cache evictions. *Audit question:* can a first-pass clean verifier detach a freshly
  dirty entry without invalidation, can a second cell hold delay retiring an already-queued fatal
  or active-txn frame, can a replacement's `shared_env` wait leave an evicted clean entry
  unrevalidated, can an unscannable raw admission stay unfenced behind a prefix, can
  already-stopping lifecycle retirement strand idle/reset waiters, or can a pre-collected
  `task_wanted` `None` probe bypass direct probing under `lifecycle`? *Required test shape:*
  `set_before_state_lock_for_test` on clean cached `A` (no-txn `+1` vs active-txn retirement),
  checking death/empty-cache/sibling refusal *before* dropping a second cell hold on fatal and
  active-txn queued data, raw/client replacement `B` `shared_env` wait with `ERROR(20)` and 8-byte
  prefix on clean evicted `A` vs stable control, held-prefix vs held-empty raw `B` behind `FIN`
  `A`, parked `wait_until_idle` and admission during wedged graceful `poll_shutdown` waking before
  unwedge while preserving the shutdown error, and parked-runtime `task_wanted` before dirty raw
  check-in and cache eviction, falsifying every guard independently.
- When a replacement session's `shared_env` wait encounters a genuine empty held cell on that
  cached replacement, keep it fenced in `session_cache` with `redefer_evict_epochs` instead of
  upgrading its own empty hold to terminal in the outgoing-`Drop` sweep, and update any matching
  capacity-rejected `Drop` participant's baseline to its latest scanned epoch by exact session
  identity before sweeping outgoing entries; scan fresh epochs observed during a re-deferred
  clean retry inside the *same* `lifecycle` critical section without unlocking first; keep
  confirmed positive `io.rx` prefixes (`ConfirmedRxPrefix`) distinct from queued epoch changes
  (`EpochChanged`) in deferred RX verifier outcomes so a confirmed prefix retires immediately even
  under a second cell hold without charging an empty queue; evaluate `rx_probe_is_unscannable`
  and `has_late_payload_since` atomically under a single `entry.core` lock
  (`rx_unscannable_and_late_since`) so `DATA + FIN` can never exempt `None` with a stale unchanged
  epoch; and retain uncached outgoing clean entries whose stream cell is held through unlocked RX
  verification before dropping and emitting `FIN`. *Audit question:* can a post-wait `Drop` sweep
  upgrade a replacement's empty hold to terminal or compare a capacity-rejected client to stale
  `(0, 0)`, can a re-deferred retry unlock `lifecycle` before scanning a new epoch, can collapsing
  confirmed prefix and epoch change into one boolean let a second hold scan an empty queue, can a
  split `core` lock let `DATA + FIN` exempt `Busy`, or can dropping an uncached entry behind a
  held cell emit `FIN` over an unread prefix? *Required test shape:* client/raw replacement
  empty-hold vs prefix with `FinReceived` `A`, capacity-rejected client class-16 vs seq-2 fatal
  during env wait, re-deferred retry hooking second RX probe with seq-2 fatal/class-16 and parked
  admission, two holds over one prefix vs queued-only class-16, `before_state_lock` dispatching
  `ERROR(20) + FIN` vs `FIN`-only on `A`'s sweep, and rejected raw `B`/evicted clean `A` held
  prefix vs held empty asserting zero `FIN` while held and on prefix retirement, falsifying every
  guard independently.
- Re-probe outgoing RX directly (preserving only an earlier positive result, never a stale
  negative) immediately before the combined atomic `(unscannable, late)` check on rejected or
  evicted entries, reconciling any epoch advance inside the *same* `lifecycle` lock; mark
  unchanged outgoing clean entries behind an empty held cell for deferred RX verification rather
  than aborting healthy siblings across both client and raw sweeps; give every rejected client
  behind a held cell strictly *one* verifier owning both the transport drop and the versioned
  reset disposition; scan fatal/active-txn first and re-defer retained outgoing entries on a
  second empty hold instead of aborting on `Busy`; and claim deferred RX verifier entries
  atomically under the exclusive stream cell lock when draining so a concurrent iterative retry
  can never reclaim and downgrade an already-drained `ConfirmedRxPrefix`. *Audit question:* can a
  stale negative RX probe or unatomic `FinReceived` check skip reconciling `DATA + FIN` or a
  buffered prefix, can an empty held cell on an open evicted entry abort healthy siblings, can a
  capacity-rejected client register dual verifiers where the second misses `remove_by_sid`, can a
  second empty hold on a retained uncached entry abort on `Busy`, or can an iterative retry
  reclaim a drained `ConfirmedRxPrefix` after another reader completes that frame? *Required test
  shape:* `DATA(16/20) + FIN` vs `FIN`-only before final outgoing check, stale negative probe then
  held prefix vs empty, open evictee `A` + client/raw `B` empty hold vs same-`A` prefix, rejected
  client behind held cell with mid-unlock class-16 vs fatal/txn, retained uncached entry with
  second empty hold class-16 vs fatal/prefix, and iterative retry paused across holder drain of
  `ConfirmedRxPrefix` + intervening dispatch vs empty control, falsifying every guard
  independently.
- On op-first reset-guard drop, compare the atomic `(unscannable, late)` check against *post-scan*
  `exact_epochs` (never pre-scan epochs) and separate genuinely unscannable RX from a changed
  post-scan epoch (handing post-scan advances to the generation-checked phase/disposal barrier
  that honors concurrent `Done`); on weak-cell misses for deferred outgoing drops, clear only the
  active token and preserve recoverable `BrokenIdle` for finalized-clean unchanged idle sessions
  (retiring only on partial/dirty RX, late epochs, active requests, or `InFlight` reset); refresh
  inconclusive RX probes directly before `Discard`/`Close` reconciliation so a now-free cell
  rescans nonfatal advances instead of aborting on stale `None`; bind any still-deferred matching
  `Drop` entry to its disposition under `lifecycle` even if a later probe on the same session saw
  a free cell across a two-hold split; and clone the current `multiplexer` `Arc` *before* every
  final RX/epoch snapshot under `lifecycle` so commit checks read `is_stopping_or_dead()`
  lock-free without blocking on `self.multiplexer` after validation. *Audit question:* can op-first
  guard drop retire healthy siblings on a nonfatal epoch change, can a finalized-clean weak-cell
  miss on an ordinary child destroy recoverable `BrokenIdle`, can `Close` settlement reuse a stale
  `None` probe on a now-free cell, can a two-hold split leave an unversioned `Drop` deferral that
  spawns a dual verifier, or can a blocking `multiplexer` mutex lock sit between final RX/epoch
  validation and committing `Armed`/`Drop`? *Required test shape:* guard drop paused after
  `pre_epochs` and after queue scan (`16+FIN` no-txn vs `20`/txn), both weak-miss sites with
  ordinary child on finalized-clean `BrokenIdle` vs partial/dirty/active/`InFlight`, `Close`
  settlement after stale `None` with free-cell `16` vs `20`/txn/prefix, two-hold split on rejected
  reset client `B`, and held `self.multiplexer` across `Clean` and dirty single-owner verifier
  snapshots with concurrent `16` vs `20`/txn, falsifying every guard independently.
- Whenever a check-in, drop, or op-first reset-guard drop evaluates an earlier RX probe that
  returned inconclusive (`Some(None)`) — whether from a transient cell hold or `task_wanted` on a
  free cell — re-probe via the direct non-I/O helper just before deciding (preserving any earlier
  positive) so a free cell never falsely aborts healthy siblings; clone `self.multiplexer` at the
  top of `finish_cache_push_inner` *before* pushing or reconciling evicted entries so no blocking
  mux mutex lock ever sits after an evicted entry's last RX/epoch check; and on a reset guard's
  final recheck under `lifecycle`, distinguish a non-prefix late epoch after disposal `Done` from
  a confirmed RX prefix, reconciling the cached entry inside the same `lifecycle` lock (with
  atomic `was_done` reporting from `rollback_rearm_to_deferred` so `rx_verification_pending` is
  never leaked on `Open` disposals). *Audit question:* can a stale `None` or `task_wanted` on a
  free cell cause op-first guard drop or child check-in/drop to abort healthy siblings, can a
  blocking `self.multiplexer` lock run after an evicted entry's last RX/epoch check without
  revalidation, or can a reset guard's final recheck retire healthy siblings on a single unscanned
  nonfatal frame once disposal is `Done`? *Required test shape:* op-first guard drop with busy
  first probe / `task_wanted` on free cell + child check-in and drop with `task_wanted` on free
  cell (active sibling send must succeed, `+1`, vs prefix retirement), `finish_cache_push_inner`
  holding `self.multiplexer` across clean replacement of evicted `A` with concurrent `16`/`20`
  (zero post-reconcile block), and guard final recheck with single class-16 vs `ERROR(20)`/active
  txn on both child-first `Done` and op-first racing concurrent clean `Done` (plus held cell),
  falsifying every guard independently.
- When a reset guard's final recheck or deferred RX verifier observes a non-prefix late epoch on a
  `Done` checkout whose session is not in `session_cache` (e.g., `settle_carrier_guard` on a
  refused-dirty carrier, `drop(client)`, or full-cache rejection), scan the session's queue via
  the disposition/base scanner under `lifecycle` (evicting cached entries strictly by exact
  `(sid, session_ptr, checkout_gen)` identity) before deciding, retiring on fatal/active-txn/
  in-flight dequeue and otherwise charging once, re-arming `Reset`, or deferring cleanly behind a
  held cell; and whenever `[MC-SMP]` frame dispatch rejects a nonempty `DATA` frame (out-of-order
  `SEQNUM`, window regression/overflow, post-`FIN` `DATA`, or unknown `SID`) on either the driver
  loop or inline `read_held` (`Buffered` or `Taken`), record sticky dirty-RX and per-session
  payload-epoch evidence *before* callers advance `io.rx` so `on_physical_transport_failure`
  publishes `BrokenUnrecoverable` rather than `BrokenIdle`. *Audit question:* can a nonfatal late
  frame on an uncached `Done` child retire healthy siblings without scanning its queue, or can
  rejecting and advancing past a nonempty `DATA` frame leave `io.rx` and `recv_queue` empty so an
  idle connection erroneously enters `BrokenIdle`? *Required test shape:* uncached `Done` late
  class-16 (free & held) vs `ERROR(20)`/active-txn across `settle_carrier_guard`, op-first racing
  `drop(client)`/full-cache rejection, and deferred verifier callback; and nonempty `DATA`
  protocol rejections (`SEQNUM 2`, unknown `SID`, post-`FIN`) on both driver `poll_reads` and
  inline `read_held` vs clean EOF control asserting `BrokenUnrecoverable` vs `BrokenIdle`,
  falsifying every guard independently.
  *Audit question:* can a guard release a reset barrier while disposal/invalidation is `InProgress`
  (including during `checkin_client` classification, while waiting on `lifecycle`, or between the
  `phase` check and `Armed` write, or violating the strict `phase` leaf-lock invariant), can
  double classification, forgetting a positive inner `io.rx` probe, or releasing `lifecycle`
  before reconciling dirty `Dispose` disqualifiers or publishing `BrokenUnrecoverable` + a
  lock-free stop gate on inner `Retire` (including grown-session cache evictions with fatal,
  prefix, or active-txn skipped payload) downgrade `Retire`, let a pre-admitted sibling check out
  a newly cached session carrying a stale txn or emit `SYN`, or strand `InFlight`, can an
  unwinding disposal guard re-arm a deferred carrier, can a deferred terminal failure hook
  self-deadlock under `lifecycle`/`session_cache` (on normal return *or* panic unwind before probe
  return), get lost when `SmpDriver::drop` races `abort()`, get stolen by a prior guard's stale
  unlocked snapshot, drop a `task_wanted` driver wake, let `SmpDriver` stamp/write a frame or
  enter graceful FIN fan-out / `poll_shutdown` after `abort()` (pre-lock, mid-turn after Frame A /
  FIN A flush, under `entry.core.lock()`, or on a non-coalescing stream in `start_batch`), skip
  `!io.rx().is_empty()` on `Terminal::ShutDown` errors, mask the original `Io(ErrorKind)` /
  `Protocol` error via early `request_abort()`, leave `BrokenIdle` alongside
  `session_recovery_disabled() == true` after a cache-probe or post-unlock abort, falsely mark a
  clean idle transport or child unrecoverable after `driver_ended` drops `Weak<SmpReadCell>`, or
  turn an active-request / deferred-rearm / active-txn failure (during `io.stream.abort()`,
  `Terminal::ShutDown`, or inline `io.fatal` before driver poll) into `BrokenIdle`, can a
  non-reset start whose stale `DATA` was drained before `FIN` (or during credit wait) freeze as
  clean, can an unfed, unmirrored, or undetached carrier scanner misframe a split binary
  continuation, miss a post-`COLMETADATA` fatal suffix on reverse `op`-before-`child` drop, or
  poison a post-withdrawal clean-`FIN` refusal, can non-MARS row decode scan `NBCROW` bitmaps or
  packed `DONE` / multi-NULL `NBCROW` streams rescan quadratically, can `ENVCHANGE 18`,
  `ENVCHANGE 0x0F`, `RETURNSTATUS`, `DATACLASSIFICATION`, `consume_buffered_token`, all-NULL or
  trailing-NULL `NBCROW` wire-row completion, streamed PLP last-column `reached_end`,
  exact-packet-end `COLMETADATA`, zero-progress or 1-byte (`0xAA`)/post-severity dropped
  `next_row_cursor`, raw `receive_token` consumed `ERROR(20)`, raw `try_read_*` / `read_*` into
  binary rows, raw `Drop`/`close`/`abort`/`settle_smp_session`, or late/split post-`ATTENTION`
  continuations (including stalled suffixes or read-ahead splits) drop or false-fire
  `DONE_SRVERROR` or class-20+ `ERROR` or wake siblings ahead of retirement, or can
  `settle_smp_session` drop no-skip provenance on zero-length `DATA` + `FIN`? *Required test
  shape:* deterministic per-instance hook-synchronized (never bare `sleep`, process-global hooks,
  signaling readiness under `SmpReadCell`, or `entered` flags instead of lock-waiter counters such
  as `waiting_count_for_test()`, testing both in-lock reconciliation windows and post-unlock pauses,
  and crossing mixed streams alongside homogeneous controls) disposal-first, guard-first,
  blocked-on-`lifecycle` late-claim, `phase`-held-across-`Armed`,
  `checkin_client`-classification-pause, double-classification, double-probe (`Some(true) -> None`),
  late-cache-push & grown-session eviction (both `io.rx`-prefix and nonfatal dirty rollback with
  active txn) with pre-cache-lock handshake, concurrent + pre-admitted sibling refusal (asserting
  both `Err(ConnectionClosed)` and zero `SYN` wire bytes) during post-push pause, and post-push
  I/O contention, and `catch_unwind` disposal-panic tests; deferred-hook tests under held
  `admit_request_until` (`lifecycle`, normal + `poll_read` panic unwind) and inner cache-push
  (`lifecycle` + `session_cache`, asserting `!session_recovery_disabled()` on clean dead transport
  before and after `driver_ended` and on bare child check-in/drop vs `BrokenUnrecoverable` on
  queued payload across both during-probe and during-`after_cache_push_for_test` aborts),
  `SmpDriver::drop` `stream.abort()` vs `mux.abort()`, `try_prepare_reset(false)` during paused
  `stream.abort()`, failing `poll_shutdown` post-unlock, and `current_thread` inline EOF/I/O error
  before driver poll (plus preserving original `Io(ConnectionReset)` / `Protocol` error during and
  after paused `stream.abort()` against concurrent `mux.abort()`), prior-guard post-unlock vs
  active-reader partial-read handoff, `publish_terminal_hook` driver `task_wanted` wake (waiting
  for cell unlock before installing hooks, asserting hook entry and both failed `lock_for_driver`
  attempts), pre-lock `SmpDriver` abort race, mid-turn Frame-A flush, 2-SID graceful FIN-A flush
  (zero FIN B / zero `poll_shutdown`), and blocked-`entry.core` `stamp_cmd` abort race (zero B
  bytes, zero seq advance, failed completion), active-op drop (both deferred death and inline EOF
  before driver poll), deferred `finish_disposal_and_rearm`/`finish_invalidation_and_rearm`, &
  active-txn `try_prepare_reset(false)` during deferred-death pause, and `Terminal::ShutDown`
  error with buffered `io.rx` vs post-discard `Pending`; non-reset consumed-before-`FIN` and
  credit-wait pre-enqueue rollback (including isolated pre-`FIN` drain and zero outgoing request
  bytes) vs 0-byte controls; no-send and paused-time grown-session cache-eviction (asserting
  `granted_growth() > 0`) same-SID vs sibling `io.rx`-prefix tests; all-four-order open-SID
  `io.rx`-prefix tests without an active transaction (with bounded timeouts); real `COLMETADATA` +
  binary `ROW` split continuation vs real split `DONE_SRVERROR`, reverse-order `op`-before-`child`
  drop on post-`COLMETADATA` `ERROR(20)` (same packet and split `recv_queue`) asserting waiting
  sibling fails before child disposal vs class-16 control, `ENVCHANGE 18` + buffered fatal
  (including exact-packet-end `COLMETADATA` + packet-2 `ERROR(20)`) sibling-wake test before
  check-in, `ATTENTION` + read-ahead split inside packet 2 payload + class-20 `ERROR` before
  `DONE_ATTN`, late/split post-`ATTENTION` continuations after parsed `COLMETADATA` (joining peer
  tasks cleanly), and stalled suffixes, `checkin_session` consumed class-20 `ERROR` (raw bytes &
  `receive_token` after `COLMETADATA` and raw-read `ROW`), queued, consumed, and
  `ENVCHANGE`-prefixed class-20 vs class-16 matrix, `ENVCHANGE 0x0F` embedded `ERROR(20)` vs
  trailing `DONE_SRVERROR`, `RETURNSTATUS` + `DONEPROC` + `ERROR(20)` / non-terminal
  `DONE_SRVERROR`, post-`COLMETADATA` (same-EOM, exact-packet-end two-packet with `FIN`,
  zero-progress dropped `next_row_cursor`, and 1-byte `0xAA` / post-severity dropped
  `next_row_cursor`), `DATACLASSIFICATION` V1/V2, async & sync `try_next_row_cursor`
  post-`DONE(MORE)`, all-NULL `NBCROW` position-only and trailing bitmap-NULL wire-row end,
  buffered & async last-column PLP `reached_end`, and raw
  `Drop`/`close`/`abort`/`settle_smp_session` (`!EOM` + verified `ATTENTION` + `DONE_ATTN`)
  `ERROR(20)` vs class-16, real binary `ROW`, non-NULL `NBCROW` binary suffix, raw
  `try_read_slice`/`read_uint24`, and externally dropped `read_row_column` with `ERROR(20)`-shaped
  binary value controls; parsed and unparsed withdrawal → clean request → clean `FIN` preserving
  active txn; truncated nonempty `DATA` across EOF, driver shutdown, direct abort, and paused
  in-flight driver/inline partial reads vs empty-cell contention; queued multi-request
  clean-first-reply tests; contended `FinReceived` probe tests; and empty-`DATA` + `FIN` vs
  `Attention`/1-byte controls across cached `Client`/`Transport`, `settle_smp_session` ->
  `checkin_session`, withdrawal, and idle EOF, falsifying each guard independently.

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
- A response consumer that loops over `DONE_MORE` (MS-TDS 2.2.7.6) must read to the final DONE and
  route every read, decode or unexpected-token failure through `retire_after_failed_drain` (which
  exempts an interruption whose ATTENTION settled), not a direct `mark_known_dead`. Precedence of
  server ERRORs collected before that failure depends on where retirement is decided: a consumer
  that retires *before* returning (the Abort-mode drain after a statement error in
  `advance_to_result_boundary`, `consume_transaction_response`) returns the ERRORs as the primary
  error; one whose caller decides retirement from the returned error type (`close_query`, the
  `Continue` walk via `abandon_failed_statement`) must return the drain failure and log the
  discarded ERRORs. *Audit question:* what does the caller see, and is the connection reusable,
  when the stream ends or desyncs *after* a non-final DONE, with and without ERRORs before it?
  *Required test shape:* drive the public request entry over `DONE_MORE` → end of stream
  (transport loss: dead, recovery still armed) and ERROR → `DONE_MORE` → unexpected token (dead,
  recovery disarmed, and the error variant the site's precedence requires); falsify by removing
  the retire call and by flipping the precedence. Every read after a non-final DONE is a new
  `.await` the caller can drop: arm a request-boundary guard before the drain (a flag settled at
  both `begin_command` and `check_connection`, as for reset verification) and pin it with the
  external-drop shape (poll to `Pending` after `DONE_MORE`, drop, assert the next request through
  each boundary returns `Error::ConnectionClosed(_)`, not merely any error). For
  transaction-manager responses, a returned read failure must also abort the transport after
  `retire_after_failed_drain` marks it dead: some
  transaction APIs send without checking the cached dead flag. Preserve the settled-ATTENTION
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
- Any connection-scoped or sticky field on negotiated settings (such as a sticky case-sensitive
  collation flag) must likewise flow through every shared connection-environment mirror (initial
  seeding, batch commit, aborted/cancelled batch mutation, resync, recovery, reset, and copy-into)
  without dropping sticky state when switching back to the non-triggering value. *Audit question:*
  when a sticky negotiated-settings field exists (or arrives by merge/carve), does every shared
  environment transition preserve and OR it into copied settings? *Required test shape:* assert
  propagation on copy-into after switching to and back from the triggering state (including inside
  one batch and across aborted/cancelled mutations, reset, resync, and recovery), falsified by
  omitting each propagation site.
- A request that fails with response tokens still unread drops the stream
  (`abort_transport`), not just the dead flag: some requests send without checking liveness and
  would read the leftover tokens as their own reply. *Audit question:* does every new early
  return that stops mid-response abort the transport, including rejections made newly reachable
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
  site, and a control where the rejected DONE ends the response and the connection stays usable,
  so neither an RPC_IN_BATCH-only gate nor an unconditional abort survives.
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
  names the variant without the value.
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
- Release mutex guards before invoking callbacks, teardown hooks, or dropping owned resources,
  and transition terminal invalidation state atomically under one lock acquisition: never chain a
  hook-triggering call onto a temporary `MutexGuard` (`Arc::clone(&lock(&m)).op()`), never pop
  owned resources in a `while let` / `if let` scrutinee whose temporary guard survives through the
  body (`drop(entry)`), never release the lifecycle lock between observing a fatal condition
  (such as skipped tokens during an active transaction) and transitioning to the terminal state,
  and always abort a shared multiplexer *before* dropping a retired session client or transport so
  no `FIN` can race abort even when retirement came from client-only state. *Audit question:* can
  a temporary `MutexGuard` stay locked across a callback or resource `Drop`, can a concurrent
  admission win a release-and-reacquire gap during invalidation, or can dropping a retired client
  enqueue `FIN` before the multiplexer aborts? *Required test shape:* hold the outer lock while a
  second thread calls the callback-triggering helper and assert inner `try_lock()` succeeds (plus
  a bounded concurrent barrier race), attach a `Drop` probe asserting the cache mutex is unlocked
  during stale-entry drop, hold a downstream lock inside invalidation to prove the lifecycle lock
  is never released while live, and assert zero `FIN` frames on client-state-only retirement.
- Reconcile multiplexed carrier guards, direct child drops, parsed withdrawals, and idle
  admission EOF probes consistently with transport settlement: carry each queued reset frame's
  refusal handle into the shared carrier guard so confirmed zero-byte stamp/peer-close refusal
  re-arms while `Pending` and stamped outcomes remain fail-closed; enforce the same `[INFO*]
  DONE(DONE_ERROR)`-only clean-answer rule on parsed multiplexed withdrawals as unparsed ones; run
  the same non-caching dirty-disposition path on direct attached-child `Drop` and on rejected/stale
  cache entries as explicit check-in; and probe idle multiplexed transports with a 3-way
  `Clean`/`Busy`/`Stopped` result *before* incrementing active-request counts (and refuse new
  session opens on `Stopped`) so unread peer EOF on `current_thread` preserves idle recovery.
  *Audit question:* does a confirmed zero-byte reset refusal, a direct child `Drop` after an EOM
  with unread tokens, a dirty cached entry, a state-mutating parsed withdrawal, or an epoch-0 idle
  EOF bypass shared-state reconciliation or turn an idle disconnect unrecoverable? *Required test
  shape:* test confirmed stamp/FIN refusal vs. `Pending`/stamped controls across reset modes,
  compare direct child `Drop` vs. explicit check-in after counted `DONE_MORE` + unread `ENVCHANGE`
  + final `DONE` (with and without an active transaction), feed unsolicited `DATA` to an idle
  cached session, drive parsed withdrawals with `ENVCHANGE 10 + SESSIONSTATE + DONE_ERROR` vs.
  plain `DONE_ERROR`, and drop an idle peer on `current_thread` before yielding at epoch 0 and
  after catch-up (with a busy-live control).
- Recheck cancellation, deadline, and multiplexer liveness immediately *after* any inline stream
  probe run under the lifecycle lock before mutating admission or reset-carrier state; reconcile
  confirmed zero-byte refused request starts across both awaited sends and externally dropped send
  futures before waking waiters or classifying teardown (keeping clean peer-`FIN` zero-byte
  refusals non-invalidating while still invalidating genuinely unread `DATA` and failing closed on
  `Pending` or stamped sends); detach and inspect idle cached sessions for unread or fatal queued
  payloads *before* publishing `BrokenIdle` on physical transport failure (without relying on
  dead-mux `Close` alone); and validate parsed multiplexed withdrawals eagerly on every token
  through EOM and zero trailing bytes across all buffer tiers (rejecting nonterminal `DONE` flags
  such as `RPC_IN_BATCH` in both parsed and unparsed validators, and retiring immediately on the
  first disqualifying token or dropped wait). *Audit question:* can an inline probe expire bounds
  or miss a concurrent abort before admission mutates state, can a clean peer-`FIN` or dropped-send
  refusal kill a preserved transaction or healthy mux, can dirty cached sessions survive into
  `BrokenIdle`, or can a parsed withdrawal await/succeed with trailing bytes, a missing EOM tail,
  `DONE(0x0082)`, or a held suffix after `ENVCHANGE`? *Required test shape:* hook `poll_read` to
  cancel/expire/retire during idle probing; seed an active transaction before clean peer-`FIN`
  refusal (reset and non-reset, awaited and dropped send future) against `DATA + FIN`, `Pending`,
  and stamped controls verifying wire-level retry reset flags; drop a peer after unsolicited
  `DATA`/`DONE_SRVERROR` + `FIN` on cached `Client` and `Transport` entries vs. clean `FIN`; and
  cross parsed withdrawals over split non-EOM `DONE_ERROR` + empty EOM, missing tail, same-packet
  trailing `ENVCHANGE`, separately queued stale bytes, `DONE(0x0082)`, held suffix after
  `ENVCHANGE 10`, and mid-await future drop.
- Arm multiplexed withdrawal retirement guards *before* writing/flushing `EOM | IGNORE`, bound
  withdrawal validation to strictly one TDS message with per-poll exact deadline gating (checking
  `Instant::now() >= deadline` on every poll and again after post-EOM probing), await catch-up
  within the same deadline when an inline post-EOM probe returns `Busy` (so partial frames in
  `io.rx` or beyond-budget backlogs cannot hide trailing same-SID `DATA` without blanket-rejecting
  busy siblings), and execute dirty-refusal shared invalidation/retirement *while still holding*
  the reset-carrier `InFlight` barrier before waking waiters. *Audit question:* can dropping a
  withdrawal during `IGNORE` flush, a `+500µs` late-ready token/tail poll, a premature EOM after
  `INFO` followed by a second message, a `ReuseProbe::Busy` partial frame in `io.rx`, or a pause
  between `settle_carrier_guard` and child `Drop` leak stale state or wake a sibling onto a dead
  transaction? *Required test shape:* drop a withdrawal future parked on `IGNORE` flush and test an
  already-expired deadline writing zero `IGNORE` bytes; test `Pending`-to-ready token and empty-EOM
  tail polls at `+500µs` past expiry under paused time; send `INFO`-only/empty/mid-token EOM
  followed by a second `DONE_ERROR` EOM; send a held partial trailing frame and a beyond-budget
  sibling backlog (with and without same-SID trailing `DATA`); and poll a waiting sibling *between*
  `settle_carrier_guard` and `drop(client)` on `DATA + FIN` vs. clean `FIN` refusals.
- Share one per-checkout once-only disposition state across carrier guards, transports, explicit
  check-in, and child `Drop` so dirty-refusal invalidation and settings recycling run at most once
  (never double-invalidating a later sibling transaction or recycling an empty settings stand-in),
  propagate pre-enqueue dirty refusals, `io.rx` `DATA` header prefixes, and queued `DONE_SRVERROR`
  fatal scans into reverse-order carrier-guard drops before releasing the reset barrier, pass the
  exact withdrawal deadline into `PacketWriter` -> `NetworkWriter::send_until` for `EOM | IGNORE`
  commits so under-lock session-core contention cannot stamp past expiry, and validate complete
  `INFO` tokens inside withdrawal replies with `buffered_info_token` rather than skipping by outer
  length alone. *Audit question:* can `settle_carrier_guard` -> `checkin_client` or reverse
  `drop(op)` -> `drop(client)` invalidate twice or miss `io.rx` prefixes, pre-enqueue dirty
  refusals, or `DONE_SRVERROR`; can under-lock `entry.core` contention stamp `IGNORE` past expiry;
  or can `AB 00 00` + `DONE_ERROR` pass withdrawal validation? *Required test shape:* start a new
  sibling transaction between early/reverse invalidation and `checkin_client`/`Drop` asserting 1
  epoch bump, 1 real settings recycle, and txn survival; test reverse drop on an 8-byte `io.rx`
  `DATA` prefix, pre-enqueue dirty refusal, and no-txn `DONE_SRVERROR + FIN` vs. ordinary `DONE`
  and clean `FIN`; hold `entry.core` across the withdrawal deadline via the inline-write contention
  hook asserting zero `IGNORE` bytes; and test `AB 00 00`, truncated, mismatched-length, and
  unpaired-surrogate `INFO` tokens against a valid split `INFO` + `DONE_ERROR`.
- Route `ReuseProbe::Busy` on idle multiplexed admission (`active_requests == 0`) through bounded
  catch-up (`see_arrived()`) outside the lifecycle lock rather than admitting directly, because
  `Busy` (contended I/O lock, partial frame, or exhausted budget) does not prove the peer is alive
  and admitting ahead of an unread EOF turns a recoverable `BrokenIdle` disconnect into
  `BrokenUnrecoverable`. *Audit question:* can idle admission increment `active_requests` while the
  I/O lock is held and EOF is already waiting? *Required test shape:* hold the multiplexer I/O
  lock, drop the peer, assert idle admission parks in catch-up with `active_requests == 0`, release
  the lock, and assert `BrokenIdle` is preserved (alongside a live-peer control that admits cleanly
  once the lock releases).
- Separate `InProgress` from `Done` in shared per-checkout carrier disposition state and run
  invalidation/retirement *before* recycling `spare_settings`: a concurrent carrier-guard drop that
  observes `InProgress` must hand off its `InFlight -> Armed` release to the disposal finisher
  rather than treating claim-time `disposed` as completion and waking siblings ahead of retirement.
  *Audit question:* can a concurrent carrier-guard drop release `ResetPhase::InFlight` while child
  disposal has claimed ownership but not yet finished invalidation/retirement? *Required test
  shape:* deterministically pause child disposal right after claiming `InProgress`, drop the
  carrier guard on another thread, assert waiting siblings stay parked, then resume disposal and
  assert dirty refusal yields `ConnectionClosed` while a clean-`FIN` control completes the deferred
  re-arm with the active transaction preserved.
- Maintain one incremental fatal-error scanner across dequeued SMP chunks and remaining
  `session.recv_queue` frames, consult dirty/fatal inbound history before granting a clean-`FIN`
  no-skip exemption (even after the child consumed the stale reply), acquire `SmpReadCell` in every
  production inline probe via `lock_for_inline` + `ReleaseNotice` (never raw `try_lock_io()`, and
  treat contended/unverifiable `io.rx` conservatively on open sessions), and place the final exact
  withdrawal deadline check *after* `smp_settlement()` (which acquires `entry.core`) immediately
  before disarming the withdrawal guard. *Audit question:* can a split `DONE_SRVERROR` across two
  `DATA` frames, a consumed pre-stamp rollback reply, a raw `try_lock_io()` skipping
  `ReleaseNotice`, or `entry.core` contention inside `smp_settlement()` leak stale state or drop a
  driver wake? *Required test shape:* split `DONE_SRVERROR` at byte 4 and mid-`DONE` across two
  `DATA` frames before reverse guard drop; fully consume a pre-stamp rollback + `FIN` reply before
  teardown across all orders vs. empty clean `FIN`; force `lock_for_driver()` contention inside the
  `io.rx` probe and assert `ReleaseNotice` wakes the driver; and hold `entry.core` across the
  withdrawal deadline between post-EOM probe and `smp_settlement()`. Also check
  `has_queued_recv_bytes()` rather than `has_recv_data()` when classifying dirty peer-`FIN`
  refusals so zero-length `DATA` frames (`MC-SMP 2.2.5`) followed by `FIN` do not falsely retire
  an active transaction; pin with an empty-`DATA` + `FIN` refusal test across teardown orders.
