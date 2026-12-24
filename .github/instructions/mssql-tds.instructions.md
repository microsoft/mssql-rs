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
  charged by every consumer and never reset per call or per inner state-machine arm — including
  teardown fan-out and partial-I/O (`Ok(small)` / `Interrupted`) loops inside a budgeted poll
  driver (hoist operation counters outside the outer loop so consecutive frames/batches in one
  poll share the cap). When a shared `&mut budget` is charged on either a direct-queued path or an
  inline-dispatched path (using a flag to avoid double charging), assert the exact post-call
  remaining budget on *both* paths starting from `budget >= 2` (so saturating subtraction cannot
  hide an overcharge) and continuing through `budget = 1 -> 0` exhaustion to verify `Pending` +
  self-wake, falsifying missing-charge, overcharge (`saturating_sub(2)`), and double-charge mutants
  independently. Any mode-transition catch-up hook invoked inside a budgeted poll (such as ending
  demand-driven streaming on end-of-message) must also charge the caller's remaining `&mut budget`
  and defer to the background driver when `budget == 0` instead of minting a fresh budget. *Audit
  question:* can a state-transition catch-up triggered inside a budgeted poll mint a fresh frame
  budget after the outer poll already spent part or all of its cap? *Required test shape:* drive
  the transition at both `remaining == 0` and `0 < remaining < cap` with ready sibling frames
  behind it, assert the exact synchronous sibling dispatch count before yielding (`0` and
  `remaining`, respectively) and that the driver task wakes to deliver the rest, and falsify by
  minting a fresh budget or dropping the driver wake. Async `poll_*` / `poll_fn` operations backed
  by in-memory queues, coalesced byte buffers, or non-blocking enqueues bypass Tokio I/O's built-in
  cooperative budget (`tokio::task::coop`), so callers looping across ready items can drain an
  entire window or driver-fed stream in one poll, starving sibling tasks, cancellations, and
  `timeout_at` deadlines. Every async queue pop, buffered-slice read, or non-blocking enqueue must
  participate in `tokio::task::coop::poll_proceed` (without nesting `RestoreOnPending` across inner
  Tokio I/O, which would erase inner decrements on drop), re-park unread bytes on `Pending`, and
  re-check cancellation and deadlines after yielding. *Audit question:* can a multi-packet async
  reader or non-inline sender drain ready items from an in-memory queue or coalesced buffer without
  calling `tokio::task::coop::poll_proceed`, or hold `RestoreOnPending` across inner Tokio I/O?
  *Required test shape:* drive > 128 ready items through each async queue, coalesced-buffer, and
  non-inline send path against a ready sibling task, an expired `timeout_at` deadline, and a
  sibling-triggered cancellation, assert cooperative yield (`polls >= 2`), byte preservation across
  the yield, and cancellation/timeout observance, and falsify each coop guard and re-park step
  independently. Test with a delay injected at each wait before
  the response, waits inside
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
  sequence), and falsify each under-lock guard independently. A side-effecting call that takes no
  deadline is not bounded by wrapping it in `timeout_at`: the timeout polls its future first, so
  an immediately ready write still lands after the deadline. A check before the call misses a
  wait inside it, such as for credit or a lock, that ends after the deadline, and a cancellation
  loses to a send ready on the same poll (`run_until_cancelled` favors completion). For a send
  that commits whole or not at all, select the cancellation first (`biased`), so one that comes
  with the credit before the next poll still wins; one that arrives during the poll that commits
  loses, so the send returns `Ok` and the next read reports it. Pass the deadline into the call
  so it is checked again where it commits, or record a late commit as sent and still report the
  timeout, or the cancellation when it won after the commit. Attach a deadline to a frame a shared
  writer holds only where missing it retires the connection anyway: the writer's stall watchdog
  ends every session on it.
  Test with a deadline already past at entry and with one that passes during a wait ending on the
  poll that would commit, and with a cancellation delivered with the credit before one poll,
  asserting zero bytes written or the bytes recorded as sent, and falsify by passing no deadline,
  polling the send first or dropping the record. When introducing a deadline-enforcing backend
  behind an existing untimed send trait or helper, audit every pre-existing `timeout`/`timeout_at`
  caller that routes through that untimed helper (standalone cancellation and retraction entry
  points included), not only newly written callers. *Audit question:* does any pre-existing
  `timeout_at` wrapper still invoke an untimed send helper instead of forwarding its absolute
  deadline into the commit path? *Required test shape:* cross zero/expired-at-entry and
  credit-after-expiry deadlines across every standalone and settlement entry point (both active and
  idle sessions, verifying zero wire bytes, unchanged timeout return, active retirement, and idle
  sibling survival) and falsify by dropping the forwarded deadline.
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
- Reject and retire on any outbound send or cancellation re-entry while a prior cancellation packet
  is unacknowledged. When an async cancellation future commits its cancellation packet to the wire
  and is then dropped before the acknowledgement arrives, re-entering any cancellation or outbound
  send path must never emit a duplicate cancellation (or new request) that could accept the first
  acknowledgement while leaving the second to contaminate a later response. *Audit question:* if a
  cancellation future is dropped after committing its packet but before its acknowledgement is
  read, can re-entering any cancellation or outbound send path emit another frame instead of
  rejecting and retiring the connection? *Required test shape:* poll each cancellation entry point
  until its packet commits, drop the future before acknowledgement arrives, queue the first
  acknowledgement, re-enter every cancellation and send path (same-path and cross-path), assert
  rejection, zero duplicate wire bytes, known-dead state, and connection retirement, and falsify
  each guard independently.
- Re-evaluate the state classifier after every async settlement, framing-tail drain, pre-send
  framing check, and typed cancellation-acknowledgement drain that promises a clean, reusable
  handle on `Ok`, and inspect every inbound buffer tier (unread bytes in the current packet,
  transport read buffer pending bytes, partial-frame slice, and underlying session receive queue)
  in that check. A peer close frame or unsolicited trailing bytes arriving behind the expected
  terminator — whether coalesced into the same frame or queued in a separate inbound frame — can
  survive `reset_reader()` and contaminate the next response, so returning `Ok` from any drain or
  cancellation path without checking every buffer tier lets stale bytes leak into the next request.
  *Audit question:* if peer termination or trailing unframed bytes arrive behind the final packet
  of any settlement, framing-tail, pre-send, or typed cancellation-acknowledgement path (in the
  same packet, same frame, or a separate queued session frame), can that path return `Ok` or commit
  the next send while stale payload remains? *Required test shape:* drive every settlement,
  `send()` / tail-read, and typed cancellation entry point with same-frame and separate-queued
  trailing payload frames (plus peer-termination and zero-byte-frame controls), assert rejection
  and known-dead marking with zero subsequent request bytes written and without retiring a healthy
  shared connection, and falsify every exit-path guard, every individual disjunct of a multi-clause
  guard, and each inbound buffer-tier check independently — including pre-send guards checking
  already-framed unread bytes and retained settlement tokens (with unframed post-EOM bytes taking
  precedence over local unread bytes) so starting a new message over a buffered reply cannot return
  the prior reply as the new response. When a post-drain reclassification marks a cleanly
  peer-closed session non-reusable on error, preserve its no-skip close classification separately
  from a failure or response-skipping close (`skips_response() == false` only when zero response
  data was skipped, while `Attention` / `Discard` / illegal-tail / trailing-byte closes and
  explicit caller `mark_known_dead` overrides still report skipped — falsifying any sibling
  state-clearing line added alongside the primary guard too). For every refused settlement answer,
  also assert whether the shared connection was retired: whenever the request may still run, or
  when an unparsed withdrawal rejects an answer that may carry unreconciled connection-wide state
  tokens (such as `ENVCHANGE` rollback, `SESSIONSTATE`, `ERROR`, or an oversized answer crossing
  its bound before or on the EOM packet — even if peer `FIN` accompanied the reply, or ended/dropped
  the drain after a non-EOM rollback prefix or truncated first packet). Never `||` a catch-all
  state check (such as `Close`) into a specific `ProtocolError` branch where it can mislabel a
  clean transport close or peer EOF as a server protocol violation; test peer EOF immediately after
  acknowledgement to confirm it does not fabricate a `ProtocolError`. When an async drain
  accumulates multi-packet validation state in future-local variables (`answer`, byte counts, or
  rolling trailers) across `.await`s, arm an RAII drop guard as soon as a complete packet is
  consumed so dropping or failing the future mid-drain invalidates the transport (and retires the
  shared connection directly for unvalidated withdrawals, even when peer `FIN` already moved the
  session out of `Established` so active-request retirement would skip) instead of letting a retry
  accept a valid trailing packet without the discarded disallowed prefix or letting siblings reuse
  invalidated shared state; when the guard preserves retryability on a pre-packet drop while the
  session is still open, persist the unvalidated-withdrawal obligation into the retirement backstop
  and settlement classifier so a later peer `FIN` followed by retry, close, abort, or owner drop
  still retires the shared connection; test consume-packet/drop/re-enter with disallowed prefixes,
  non-EOM prefix + peer `FIN` (read failure and dropped guard), truncated first packet + peer `FIN`,
  `poll pending -> drop wait -> peer FIN -> retry/close/abort/drop -> sibling send`, and a live
  partial-first-packet control, falsifying the drop guard, its retirement clause, and the backstop.
- Record a terminal fact before awaiting what frames it. A token that ends a request, such as an
  ATTENTION acknowledgement or a final DONE, can arrive in a packet that is not its message's
  last. Record that the request ended before draining the framing tail, so a tail that times out
  or fails ends only this session instead of leaving the request looking active, which retires
  the shared connection. Record it wherever the token is accepted as terminal, for every token
  the acceptance check admits: a parser that records the end for a narrower set (only the kinds
  and statuses that end an ordinary response) leaves the others looking active. *Audit
  question:* on each path that sees a terminal token, can an await or a failure come between
  seeing it and recording it, can a drop there lose what the token settled, and does every token
  the path accepts record the end, or only those another check also recognizes? Until the tail is
  read, only the waiting future may hold what it settled, such as a rollback, so a drop during the
  tail must end the session. *Required test shape:* send the token in a packet without end of
  message, then a missing and an invalid tail, and drop the wait during the tail, through every
  entry that reads it (a cancellation with a timeout, an interrupted read) and for every token
  kind the acceptance check admits, with and without each status bit a narrower check tests.
  Assert the error or the refused next send, that the transport is dead and that the shared
  connection stays up, and falsify by recording the fact after the drain, by arming no drop guard
  and by recording it only where the parser does.
- Repeat a pre-send receive-queue check at the commit. An await between the check and the commit
  (a credit or lock wait) makes the check stale, and the frame granting the credit may carry stale
  data itself. Check again on every commit path, under the lock that orders inbound dispatch and
  before reserving credit. *Audit question:* can response data arrive between the check and the
  commit on any path that commits a request start? *Required test shape:* queue stale data during
  the wait through each commit path (inline and queued), assert that only the transport dies, with
  no credit spent and nothing written, keep a credit-only control and a passing control for each
  send exempt from the check, and falsify each commit-path check and each exemption. Check where
  the frame is stamped, not where it is queued: a frame queued for another task to write takes
  its place on the wire only when that task stamps it, possibly in a batch with the frame ahead.
  The stamping holder of the stream also holds the bytes read but not yet dispatched, so check
  those too; only bytes still in the socket at the stamp, and a header prefix too short to name
  its frame, pass unseen, like bytes in flight (a
  writer that stamps before it reads narrows the gap, it does not close it). Test on each
  stamping path with stale data dispatched while the request waits behind a write in progress,
  and with stale data left in the read buffer (a frame still arriving, or one a read's frame
  budget left over). A frame still arriving counts once its header prefix names it (kind,
  session and length); test the split one byte before that point, at it and inside the rest of
  the header, on each path. A sender that hears the refusal must undo exactly the facts it recorded:
  every fact its commit callback wrote, including a record another layer reads, such as a reset's
  dispatch, and an obligation that predates the request, such as bulk data still owed. A call the
  callback made cannot be undone, so its contract must say queued, not written. Assert each of
  those facts against its value before the send. Tell a refusal from a failure of the shared
  connection, which can fail a frame being written with the same error: undo only while the
  connection is alive, and test a shared failure during the start's pending write with its facts
  kept. A refusal at the stamp reaches only a sender
  still waiting, so also test a sender dropped once queued: its settlement must be that of a
  start that went out.
- Propagate driver-published shared-transport death through every socket-free cached liveness
  predicate, and mark a single logical handle dead on every closed or refused send — including
  per-session peer close while the shared connection stays alive. On a multiplexed transport whose
  background driver observes peer EOF or sibling connection retirement asynchronously, cached
  liveness checks cannot read only a per-handle local flag that stays false until that handle
  performs failing I/O; and a send error path that gates its local dead flag on shared-transport
  death alone misses a peer close of just one logical session, leaving cached and live liveness
  predicates reporting healthy forever after failed sends and leaving a queued request start's
  pre-stamp facts dirty. *Audit question:* when a shared driver observes EOF or sibling retirement,
  does every cached (non-probing) liveness check on an untouched handle report dead before I/O —
  and when the peer closes only one logical session before or during a send, does every send path
  mark that handle dead (and undo unstamped start facts while the shared connection is alive)
  without retiring siblings? *Required test shape:* drive peer EOF and sibling retirement with an
  untouched handle (healthy and parked controls), plus peer-closed sends across idle, credit-wait,
  queued-start (refused at stamp, asserting restored start/reset facts and clean closed error on
  retry), continuation, and client-level request paths asserting local dead state and sibling
  survival; falsify each liveness gate and rollback clause independently.

## Testing & Validation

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
