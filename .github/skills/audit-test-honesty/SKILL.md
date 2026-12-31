---
name: audit-test-honesty
description: Catch cheating or vacuous tests — self-referential oracles, unanchored round-trips,
  vacuous asserts, swallowed failures, vacuously-satisfied loops, diverted paths, aggregate-keyed
  oracles, setup inside timing windows, timed holds behind "not yet" asserts, self-counted reuse,
  and single-point coverage — and
  falsify load-bearing guards via targeted mutations. Use when writing or reviewing tests across
  mssql-rs crates, during periodic test sweeps, or after a weak test lets a bug slip through.
---

# Audit Test Honesty

A green test you cannot trust is worse than no test: it advertises coverage that does not exist.
This skill catches vacuous and tautological tests **before** PR review, complementing the
post-hoc checks in [`code-review`](../code-review/SKILL.md).

In a TDS/SMP driver, the most common trap is an unanchored round-trip (`decode(encode(x)) == x`)
where both halves share the same wrong byte layout. Always anchor against an independent oracle:
literal spec bytes from `[MS-TDS]` / `[MC-SMP]` (`docs/protocols/.local/` or
[`docs/protocols/README.md`](../../../docs/protocols/README.md)), `mssql-mock-tds` wire capture,
live SQL Server, or a verified reference driver (`msodbcsql` / `Microsoft.Data.SqlClient`).

## When to use

- Before finishing tests for any value-producing code (wire serializers/parsers, type conversions,
  token readers, FFI marshalling, ODBC diagnostics).
- When reviewing a diff that adds or changes tests.
- As a targeted sweep after [`harvest-lesson`](../harvest-lesson/SKILL.md) finds a test gap.

## When NOT to use

Do not flag legitimate patterns: explicit negative-case rejection checks (`is_err()` paired with
error-variant/SQLSTATE assertions), clearly commented smoke tests, or intentional opt-in
integration tests guarded by env vars (such as `vector16` or `KERBEROS_TEST` in `mssql-tds/tests/`).

## The cheating-smell patterns

1. **Tautological / self-referential oracle.** Expected values are produced by calling the same
   function (or a copy of its logic) under test, or a unit test pins a mock's own fabricated
   response shape (such as asserting that a prepare-only or unimplemented system procedure returns
   result rows) instead of checking SQL Server's wire contract. *Audit question:* does the expected
   token sequence match what SQL Server actually sends for this operation? *Fix:* assert against
   hand-computed literals, spec bytes, or an independent external oracle. A procedure can return
   metadata without rows. Measure omission independently of explicit defaults. Dropping column
   descriptions while preserving handles, replacing a NULL output with no token or substituting
   success for an error must fail the test. A **differential test** (fast path vs established
   path) turns into this smell when a later change routes the established path through the fast
   path's new helper: both sides then share that helper's logic, including its pointer and offset
   arithmetic. Audit question: does the baseline still reach any code the candidate does not, for
   each property the test claims to pin? *Fix:* pin the shared part with literal expected bytes,
   lengths and untouched sentinels, at a nonzero row and displacement for delivery code. *Falsify:*
   mutate the shared helper (for example drop an offset term) and confirm the literal test fails
   while the differential test still passes.
2. **Round-trip with no fixed-bytes anchor.** `decode(encode(x)) == x` lets symmetric bugs cancel.
   *Fix:* pair with a fixed-bytes test pinning exact wire bytes
   ([`protocol-to-tests`](../protocol-to-tests/SKILL.md)).
3. **Vacuous value oracle.** Only checking `is_ok()` / `is_some()` / `!is_empty()` /
   `matches!(_, Variant(_))` without inspecting the decoded value, SQLSTATE, or bytes. *Fix:*
   assert the exact value/error. A check that reads a mock's evidence (negotiated modes, tokens,
   counts) — or discards the mock engine's returned telemetry struct with `_` (such as
   `let (result, _) = task.await...`) — without asserting the recorded violation list is empty is
   this smell: the mock may still answer deviations a server tolerates, so the responses and
   `Ok(())` look right for a broken client. *Audit question:* does any success test destructure
   `(result, _)` or skip asserting `protocol_violations.is_empty()`? *Falsify:* a record carrying
   one tolerated violation, or a client mutant that commits one (such as a nonzero `SYN` `SEQNUM`),
   must fail the check and name it. Reading a mock server's telemetry right after stopping its
   accept loop without first waiting for every detached connection handler to close
   (`is_transport_closed`) is the same smell: late teardown/`FIN`/EOF violations are published
   only when each handler exits.
   *Audit question:* does the test wait (with a timeout) for every detached handler to mark its
   transport closed before asserting final `protocol_violations`? *Falsify:* inject a late
   teardown/EOF violation after accept-loop shutdown and confirm waiting for transport closure
   observes it. A **partial emitted-value oracle** is the same smell: asserting a
   stable prefix or command marker in generated shell, CLI or YAML output can stay green after a
   discriminating suffix, argument or quoting change. Ask which one-token mutation the assertion
   still accepts. *Fix:* compare the complete independently expected value in every emitter branch;
   for a validator, execute accepted and rejected inputs. *Falsify:* delete a required suffix or
   accept an invalid input and confirm the test fails for that mutation.
   A mock peer that waits until its accumulated received bytes *end with* an expected packet is
   the same smell on the wire: another packet whose payload ends with those bytes satisfies it.
   *Audit question:* could the expected bytes arrive inside some other packet and still pass?
   *Fix:* read message by message using each packet header's length and EOM bit, consume the
   messages expected before it, then compare the whole next message. *Falsify:* send the
   expected bytes as the payload of a different packet type and confirm the peer rejects it.
   When the contract requires a specific error variant, `is_err()` accepts unrelated failures.
   *Audit question:* could a timeout, protocol error, or I/O error satisfy a test that promises
   `ConnectionClosed` (or another named variant)? *Required test shape:* assert the exact variant
   with `matches!` and make an alternate error variant fail the test. If the same variant can
   also come from a guard that rejects the call before the request is sent (a busy-connection or
   input check), the variant alone can't show that the request was sent. Ask whether removing
   the step that makes the request sendable still passes; *required test shape:* assert the
   distinguishing message and the request bytes on the wire. Likewise, asserting only
   one field of a multi-field state-machine outcome struct (such as one wake or cleanup flag)
   leaves sibling flags unpinned — ask whether flipping any other field still passes; *fix:* assert
   full struct equality (`assert_eq!`) on every transition arm and falsify by flipping each boolean
   field independently. Can a wire error keep its number and token order but change severity?
   Assert the measured class too and mutate it independently of the number.
4. **Assertion-free smoke test.** Unwraps operations and asserts nothing without stating in a
   comment that it is strictly a no-panic smoke check.
   If an operation also assigns a name, can a successful follow-up ignore it? Use an operation
   that resolves the exact name, and substitute a different name to falsify the oracle.
5. **Vacuously satisfied loop or branch.** `assert!` inside a `for`/`while`/`if` that can run zero
   times (e.g., an empty result set or token stream), or a seeded-PRNG stress loop whose branch
   is double-gated behind both a random draw and a periodic step condition so one arm never runs.
   That includes a read-until-error loop (`while next()?.is_some() {}`) that expects a failure:
   it accepts the failure on the first call just as on the intended one, so a skipped
   precondition read passes.
   *Fix:* assert the expected count first (`assert_eq!(row_count, N)`); for a read-until-error
   loop, assert each preceding read returns its value, then require the failure on the exact
   call; for a seeded stress loop,
   schedule periodic transitions outside the random draw and assert non-zero (or exact) execution
   counts for every arm. *Falsify:* re-gate or skip one arm and confirm the execution-count
   assertion fails.
6. **Swallowed failure.** An error on the tested path becomes a value the assertion accepts:
   - `unwrap_or(None)`, `unwrap_or_default()` or `unwrap_or_else(|_| …)` on a `Result`, turning
     the error into the "no value" the test then expects;
   - `.ok()` followed by an `is_none()` / `is_some()` assertion, which passes on an error as
     readily as on the expected outcome — including framed-stream test readers that call
     `read_exact(...).ok()?` on headers or payloads so `UnexpectedEof` on a truncated frame
     masquerades as clean 0-byte EOF under `assert!(next_frame.is_none())`, or callers that wrap a
     strict frame reader in an outer short `timeout(...)` and treat `Err(Elapsed)` as "nothing
     written" after byte 0 was already consumed on an open stream;
   - `let _ =`, `if let Err(_) = … {}` or `.ok();` on the call whose outcome the test asserts;
   - a spawned peer or server task that asserts what it received, but is `abort()`ed, dropped or
     left pending instead of joined, so its panic never reaches the test; the client-side outcome
     alone often passes when that peer-side precondition (a request or signal that was never sent)
     fails.

   *Fix:* propagate with `?` / `unwrap()`, or match the exact error variant a test that expects an
   error is about, and assert the outcome. In a framed-stream test helper, return `None` only on
   `Ok(0)` before byte 0 or when a first-byte-only wait expires with zero bytes read, and panic (or
   return `Err`) on truncated headers/payloads once byte 0 arrives — falsified by feeding partial
   header and partial payload bytes both before EOF and with the stream kept open. Join a peer task
   with a bound and unwrap its result, returning whatever it must keep alive or report (its stream,
   a late write's outcome). `let _ =` on
   cleanup after the asserted result was captured is acceptable when a comment says why the
   cleanup's outcome does not matter.
7. **Always-true predicate.** `assert!(true)`, `assert_eq!(x, x)`, `assert!(len >= 0)` on `usize`,
   or dead branches asserted as tautologies. A post-state the setup already satisfies is the same
   smell: a release asserted to leave capacity `0` passes a no-op when capacity started at `0`.
   *Fix:* replace with a falsifiable assertion, asserting the opposite pre-state first.
8. **Fossilized disabled test.** Forgotten `#[ignore]` or commented-out assertions not tied to a
   documented opt-in test matrix (unlike documented `VECTOR16_TEST` / `KERBEROS_TEST` gates).
   *Fix:* re-enable with a real assertion or remove and track the gap in an issue.
9. **Honest-but-narrow (single-point) coverage.** Real oracle, but only one point of a multi-valued
   space is tested — e.g., only nullable columns (missing `NOT NULL`), only 2 packets (missing
   multi-packet overflow/flow control), only short values below `PacketWriter` flush threshold, or
   only `mssql-tds` without the binding path. Two shapes recur: a **success-path-only invariant**,
   where a release, reset or cleanup is asserted after success but never after an error return,
   early exit, cancellation or timeout; and a **knob in isolation**, where a configuration option
   is tested alone while the other options acting on the same output are never combined with it.
   *Fix:* enumerate load-bearing dimensions, exit kinds and knob combinations included, and run
   [`variant-hunting`](../variant-hunting/SKILL.md).
   Does a split-message test read only after the last fragment or send the next frame only after
   the reply? Check silence before the final fragment, then coalesce it with the next frame.
   Falsify with an early reply and by dropping buffered bytes on that transport independently.
   Authentication fixtures with multiple principal aliases on one account can hide a wrong target.
   Ask whether removing the intended port or realm would still authenticate through an alias.
   Require a fixture with only the intended principal, a wrong-target rejection, and exact
   imported-name/name-type assertions for generated and explicit targets.
10. **Diverted path: the test never runs the branch it names.** Setup or the harness sends
    execution elsewhere while the outcome assertion still passes:
    - setup pokes internal state (a private setter clears a cache tag, a generation counter is
      bumped instead of reconnecting, a gate is stubbed away), so the production branch is never
      reached;
    - an optimistic mock writes permissive stubs directly into an already-active search path
      (such as the mocked `PATH` directory) instead of modeling the real package manager's
      off-path layout and runtime restrictions (such as a keg-only/`libexec/bin` prefix or PEP 668
      `externally-managed-environment`), hiding a missing `PATH` export or venv requirement;
    - the input takes another route than the one named (handled inline where the test means
      queued, or before the state the test set up exists);
    - a cleanup or follow-up call meant to meet a dropped or closed stream instead reads fixture
      bytes already buffered client-side and fails on them with an error that has the same
      side effect (a protocol error that also retires or disarms), so the closed-stream path never
      runs; add a leg that withholds those bytes and assert the closed-stream error itself;
    - an earlier or sibling guard rejects first with the same outcome (a liveness check ahead of
      a rollback, a write error ahead of an end of stream, a later check rejecting the same input,
      or a multi-guard test reusing an already-exhausted fixture — such as a session with zero
      remaining credit — so a later eligibility check masks deleting an earlier compound-guard
      clause); *Audit question:* in a multi-clause guard test, is every other precondition still
      satisfied (explicitly asserted on a fresh or reset fixture) right before tripping the clause
      under test? *Required test shape:* assert eligibility immediately before tripping each clause
      of a compound guard and falsify by deleting every clause independently;
    - a timeout guard (e.g. tokio's `Timeout`) polls its inner future once more on expiry, so a
      test that counts polls or wakes through the guard can pass while the future never yielded;
    - a gate or check whose failure path no test executes, so a green run says nothing about
      whether it can fail;
    - the caller repeats the cleanup under test: a callee's reset or abort is asserted through an
      outer API whose own error path performs the same reset, so deleting the callee's guard
      leaves the end state unchanged. *Audit question:* does any caller on the asserted path
      redo this cleanup on the same outcome? *Required test shape:* drive the callee directly, or
      through a caller that does not repeat it, with a control where the cleanup must not happen,
      and falsify by deleting each operand of the callee's guard;
    - a fail-closed guard keyed on a flag that a script sets partway through, checked only by
      asserting the source order of the flag and the guard, so an earlier successful exit that
      skips setting the flag also skips the guard;
    - the environment overrides the configuration the test requests: a server that forces
      encryption, or a provider override such as LocalDB's plaintext connection, so a loop over
      encryption modes can run one transport twice;
    - the host exposes multiple accepted outputs for mutually exclusive configurations (for
      example, equivalent artifacts registered for two registry bitnesses), so a wrong selector
      passes a smoke assertion by coincidence;
    - a branch on an observed runtime value picks which assertion runs: a host-speed gate, but
      also a measured rate or count (`grew == 0`, a result inside an expected range), so a run
      can take the weaker arm and still pass;
    - a later cleanup on the same path (a close, retire or drop) produces the same end state as
      the guard under test, so reverting the guard alone still passes; or the fixture lacks the
      precondition the case names (a case "after a collected statement error" whose stream
      carries no ERROR token). *Audit question:* would the asserted outcome still hold with the
      guard reverted once later cleanup runs, and does the fixture carry every state the case
      name claims? *Required test shape:* observe the guard's own effect when it fires (peer EOF
      right after a rejection, before any cleanup call, through an entry point with no cleanup
      of its own after the guard), build each named precondition into the fixture, assert each
      step the case names before the failing one (a "row path" leg reads a row first), and
      build reuse controls as in [Unread-response retirement tests](#unread-response-retirement-tests).
    - a fault trigger (a cancel, timeout or injected error) fires on a timer or on the peer's
      write before the steps ahead of the target have run, so the expected error comes from an
      earlier step or site (steps that propagate with `?`, or a pre-cancelled read that takes the
      ATTENTION path with tokens still buffered) and the target is never reached. *Audit
      question:* could the asserted error be raised before the step or site the case names?
      *Required test shape:* when the test itself drives each earlier step, unwrap or assert
      each one, then arm the trigger from the test (a oneshot or `Notify`); when the target sits
      inside a single call, fire it from a client-side stream wrapper once the read blocks after
      the whole prefix was delivered (or from a paused-time sleep that only advances while the
      client is blocked). Either way, show a site mutant survives a premature trigger but not
      the real one.

    **Audit question:** could the configuration or branch fail while the host-dependent outcome
    still satisfies the assertion? **Required test shape:** pin the selector independently of
    host state, with distinct fixtures or a platform-independent source/assertion check, and
    retain the host-dependent check only as a separate integration smoke.
    *Fix:* drive the real state transition and verify both sides of the branch (hit vs. miss, fast
    path vs. fallback, stale vs. current). Assert the path taken — a probe, counter, exact error or
    frame trace — not only the outcome, and count wakes on the future's own waker. Removing the
    guarded branch must fail the test, and each gate needs a test that drives it to its failure.
    Pair custom compatibility or validation heuristics with valid edge-case controls that the real
    target accepts so over-broad rules do not produce false positives.
    Assert the negotiated configuration (e.g. `is_encrypted()`) where the environment guarantees
    it, and record it where it does not. Count every branch whose condition is an observed value,
    not only host-speed gates, and record the value and the arm it took. Record in output the run
    keeps: nextest prints a passing test's output only with `--success-output` (or the profile's
    `success-output`) or `--no-capture`, and pytest only with `-s`, `-rP` or `-rA`.
11. **Aggregate-keyed oracle.** A gate or assertion keys on an aggregate (combined throughput,
    pooled connections, whole-run counts) while the behavior under test is per unit (per session,
    leg, or connection), so it can pass when no unit qualifies and fail falsely when one does.
    *Fix:* key the oracle on the unit.
12. **Setup inside a timing window.** A test that bounds elapsed time, or races an operation
    against a delay (a held lock, a delayed answer), starts its clock or the delay before
    variable-cost setup is done: an import, a source or fixture build, a connection, first-use
    initialization. The setup's cost then lands inside the window. Against an upper bound it
    fails a correct run; against a lower bound it can stand in for a wait that never happened;
    and a delay that runs out during setup lets the operation arrive after it, so the race the
    test names never runs (#10). What counts as setup follows from the production clock the
    window stands in for, not from the test's stated intent: when production times a block from
    its first packet, the server's time to that packet is setup.
    *Fix:* name the production clock the window predicts, where it starts and stops, then finish
    all setup before starting the clock and the delays it races.
    *Falsify:* inject a slow setup (e.g. 800 ms). A window with an upper bound, or a race, must
    still pass with the setup before it and fail with the setup moved inside. A window with only
    a lower bound passes either way, so also remove the wait under test: the test must then fail
    with the setup before the window. The mirror case: a counter divided by the window's seconds,
    such as SQL Server CPU per timed second, is read around the whole sample while the clock
    excludes the sample's setup, cleanup or validation (a TRUNCATE, a commit, a correctness
    query), so their cost lands in the numerator only. *Fix:* read the counter where the clock
    starts and stops, and make an untimed request fail while a counter window is open. *Falsify:*
    a scripted counter that advances only between windows must leave the total unchanged, and an
    untimed request moved inside a window must fail the sample.
    Likewise, a multi-phase timeout test whose injected delays sum to less than the budget relies
    on incidental polling or process-spawn overhead to cross the deadline and can validly succeed
    on a faster host. *Audit question:* do the injected phase delays alone exceed the total budget
    with zero polling overhead while each phase remains below a freshly reset per-phase limit?
    *Fix:* size injected delays so their sum exceeds the budget independently of polling latency,
    and assert the later phase was entered before expiry. *Falsify:* reset the later phase's
    deadline to a fresh per-phase budget and confirm the test catches it.
    A timeout error can arrive too late. Does the watchdog bound the operation itself
    or only its mock peer? Bound the operation above its budget but below a deliberately
    oversized retry delay. Bypassing the delay guard must trip the watchdog even if the
    operation eventually returns the expected error.
    Three related timing-test traps appear when shrinking budgets to speed up tests:
    - **Live-clock assertions across shared-deadline loops:** a `1s` budget on an
      integer-second clock (such as `date +%s`) can drop to `0s` before the timed command starts
      when a second boundary falls between reading the clock and computing remaining time; and
      whenever multiple bounded calls (such as liveness `inspect` and probe `exec`) share one
      live deadline, the final second can legitimately expire inside an adjacent call rather than
      the asserted exit branch, so tuning the live window (`5s -> 7s`) never makes an exact
      branch message or iteration-count oracle deterministic under load on slower shells. *Audit
      question:* can a clock tick or an adjacent bounded command legitimately catch the live
      deadline under CPU load and bypass the asserted log line or iteration count? *Fix:*
      separate the invariants — test single-call bounding with a deterministic hang-then-succeed
      fixture under a generous outer deadline (giving the shared per-call timeout `>= 2–3s` so
      the nominally-succeeding call cannot cross a `1s` whole-second boundary during process
      startup/reaping on slower shells), and drive multi-phase or attempt-deadline expiry
      with a deterministic fake clock that advances only at simulated slow calls (or accept every
      valid deadline exit). Leave `>= 2s` before any real-clock single call (`>= 4s` when a
      preceding command shares the window) and stress-test under parallel CPU load on the slower
      host.
    - **Undistinguished sibling timeout knobs:** raising a sibling timeout or keeping an elapsed
      upper bound wider than a sibling timeout lets a mutant that substitutes the sibling knob
      pass silently. *Audit question:* after any budget edit, does replacing the tested timeout
      knob with each sibling knob exceed the test's elapsed bound or break a phase assertion?
      *Fix:* set sibling timeouts strictly above the elapsed ceiling (or assert phase-specific
      retries) and re-falsify every sibling-knob substitution mutant after tightening budgets.
    - **Whole-response timing on split-delivery delays:** timing a multi-part response from
      request submission through the final terminator collapses unheld prefix delivery and
      trailing-packet withholding into one interval, so delaying the entire response and emitting
      both parts together still passes. *Audit question:* if the peer delayed the whole response
      and sent the payload and trailing marker back-to-back, would the test still pass? *Fix:*
      read and assert the non-terminal prefix separately first, probe that no trailing packet
      arrives during a short read timeout, then assert the trailing packet arrives after the
      withhold interval; falsify by moving the delay ahead of the full response.
13. **Self-counted reuse.** A reuse or caching test asserts only the cache's own hit and miss
    counters, which cannot see the reused resource reallocated, re-created or grown on a hit.
    *Fix:* assert the reused resource itself: its capacity, its identity or address, or the
    allocation count around the hit.
    *Falsify:* a mutant that reallocates the resource on reuse must fail the test.
    When asserting zero-copy slice identity by address after a multi-step read that may grow its
    backing buffer (such as a partial read triggering `reserve`), compare the returned slice
    against the buffer's *post-split* live pointer rather than a pre-read base address that
    `realloc` may legitimately move on another allocator. *Audit question:* can a legitimate
    reallocation between setup and split move the backing allocation away from a pre-captured base
    pointer? *Falsify:* drive a reallocation before the split and confirm the zero-copy assertion
    still passes while a copy mutant still fails.
14. **Undereferenced index or offset.** A test checks that a generated index, offset, or pointer
    contains an expected key without dereferencing every entry against the target output, and
    without testing multi-line or boundary inputs that shift physical offsets.
    *Fix:* dereference every emitted index or offset against the written artifact, including
    inputs with embedded line breaks or variable-width items.
15. **Timed hold behind a "not yet" assertion.** A test asserts that something has *not* happened
    yet (a release did not wait, a teardown left work running), and the work it watches ends after
    a fixed sleep rather than on a signal the test sends. A slow or descheduled test thread lets
    the sleep expire first, so a correct implementation fails; and when the work does finish,
    nothing bounds how long a wrong one that waits for it blocks.
    *Audit question:* does every "still running" assertion hold the watched work behind an explicit
    release the test sends after asserting, with a bounded fallback so a wrong wait fails rather
    than hangs?
    *Fix:* park the work on a release signal with a timeout well above the suite's assertions, send
    the release only after the negative assertion, then let the work run a short fixed tail so the
    following "it waited" assertion still separates a join from no join.
    *Falsify:* a mutant that waits where the test expects no wait must fail within the release
    timeout, and one that skips a required wait must fail the positive assertion.
16. **Post-state oracle for an in-flight value.** A test sets up stale state the operation must
    replace before it does its work, then asserts only the state after the operation returns. When
    the operation also clears that state on exit, or the test harness ignores the stale value (an
    in-memory transport that never expires a zero timeout), skipping the replacement leaves the
    after-state unchanged and the test passes.
    *Audit question:* does the oracle observe the value the operation used while it ran, or only
    one that cleanup sets anyway?
    *Fix:* record the value at the point of use (the budget each read received, the handle a send
    carried) and assert it, alongside the after-state.
    *Falsify:* keep the stale value at entry while leaving the exit cleanup intact; the test must
    fail.

## Unread-response retirement tests

Test recipes for the `mssql-tds` rules on response consumers and early rejects that leave tokens
unread ([`mssql-tds.instructions.md`](../../instructions/mssql-tds.instructions.md)). Each item
closes a way such a test passed with the guard reverted.

- **Failure legs.** Drive a decode failure and a rejected side effect (a malformed token fails the
  read, a well-formed but rejected ENVCHANGE the side effect) at the top level and inside a row
  set, with and without a preceding fatal ERROR that already marked the connection dead. Cover
  `ConnectionResetNotAcknowledged`, with and without a preceding nonfatal ERROR, under every
  reader the change touches.
- **Discarded-ERROR counts.** Where a reader logs discarded ERRORs, test the count at every exit
  that fails the request (read and side-effect failures at each nesting level, DONE-error
  rejections, count mismatches) with ERRORs in a completed set, in the failing set, in both and in
  neither, delivering the failing set's ERROR at the failing level so the nested collector is the
  one counted.
- **Settled cancellation.** For each interruptible read routed through the retire helper (a token
  read or a nested row-set drain; synchronous side-effect handlers cannot raise one), the peer
  acknowledges ATTENTION only after the whole next message after the request equals the ATTENTION
  packet (smell 3). Require the error the reader's precedence requires, the connection live,
  recovery armed, and a follow-up reading its own reply.
- **Recovery.** Arm recovery first. After a protocol reject with unread data, assert peer EOF and
  recovery disarmed right after the rejection and after any cleanup call; after a terminal one,
  the site's own policy. Assert it in a leg with no internal cleanup after the site. Vary the DONE
  kind and each continuation bit on every read path, rows included, and assert per
  `BatchErrorMode` where the modes retire differently.
- **Site isolation.** A site whose error later reaches a retiring helper or `close_query()`
  survives the dead-flag mutant alone, so every leg that claims a site reads the peer to EOF right
  after the rejection, before any cleanup or follow-up. An entry point that retires before
  returning (an `advance_*` that abandons, any `BatchErrorMode::Continue` read) pins the public
  outcome only: reach the site through a path without internal cleanup, or drive it directly, and
  say which legs isolate which sites. A follow-up refused as busy proves only the busy guard: call
  `close_query()` first when the rejection leaves the batch open. Add a leg that withholds the
  fixture bytes a cleanup call could fail on, so it meets the dropped stream (smell 10).
- **Reuse controls.** Send the follow-up's reply only after the peer reads the follow-up as a whole
  message and asserts it is a request the server would execute (packet type, no IGNORE bit,
  ALL_HEADERS wholly in the first packet, request body; payloads joined without continuation
  headers), never preloaded. A shared wire-oracle helper gets fixtures of its own: a valid split,
  each malformed shape it must reject, and a multi-packet message followed by the next one, each
  with the writer dropped so a parser that misses EOM fails at EOF instead of hanging. Put a token only that reply carries (a
  distinctive INFO) before its DONE and assert the client received it: any leftover DONE,
  DONE_ATTN included, satisfies a success status. Mutant: change the follow-up's request type on
  the wire; the peer must fail.
- **Interruption arms.** Each failure arm that sets the dead flag needs its own leg: a transport
  already dead (assert nothing was sent), a read that never finishes, a read that finishes but
  DONE_ATTN is withheld, an undecodable reply to ATTENTION, a stalled ATTENTION write, and a peer
  dropped before the write (assert the stream is gone). Falsify each arm's abort on its own.
- **`[MC-SMP]` teardown.** After DONE_ATTN with a failed framing tail (and no fatal ERROR,
  DONE_SRVERROR or unvalidated withdrawal), require the session released,
  that session's FIN as the next non-ACK frame while the transport is alive, and a sibling send
  that succeeds. With DONE_ATTN withheld, on both the explicit send and the interrupted read,
  require the session released, peer EOF with no FIN, and a sibling send that fails.
  `SmpSettlement::Close` also describes a dead session still attached, so assert the release.
- **Bounds and oracles.** Bound every client call (setup and sibling sends included) and join every
  spawned peer under a timeout whose message names the case (smell 6). Before pushing, grep the
  diff for a `JoinHandle` awaited outside a timeout, and falsify each new bound with a peer that
  never finishes. An EOF or no-FIN oracle returns nothing only at EOF and panics when its wait
  elapses, never one that also returns nothing on timeout.
- **Falsify** by removing the retire call at each site, replacing it with an unconditional
  `abort_transport()`, a dead-flag-only mutant, and flipping the precedence.
- **Process.** When a gate changes, rewrite its comment as one rule rather than appending a clause
  that contradicts it. Describe a settlement contract by the outcome that settles it and name
  every path that does not (never sent, never acknowledged, acknowledged with a failed tail),
  not by whether an acknowledgement arrived. When a merge widens a rule, re-run its sweep over
  the branch's own tests.

## Falsification protocol

Static inspection alone misses tests that pass through an unintended path or a coincidentally
coupled side effect. For every behavior-bearing diff (wire parsing, caches, perf fast paths,
lifecycle/origin guards, FFI boundaries):

1. **Enumerate every load-bearing guard introduced or changed in the diff:** `if`/`match`
   conditions, cache hit/skip predicates, fast-path gates, origin/generation checks, invalidation
   or reset writes, and boundary comparisons (`<` vs. `<=`, `==` vs. `!=`).
2. **Apply one surgical mutant per guard class:**
   - **Cache / skip guard:** test both an always-hit mutant (e.g. `if cached.is_some()`) and an
     always-miss mutant (`false`) so staleness rejection and fast-path entry are both guarded.
   - **Fast-path / cold-outline gate:** bypass the gate (take the fast path while cancelled,
     expired, or contended) or disable the cold path.
   - **Invalidation / reset write:** delete the clear or invalidation line and confirm an
     *observable* behavioral assertion fails — not only a white-box field read.
   - **Boundary / validation check:** flip `<`↔`<=`, drop a check, or invert a predicate.
3. **Isolate coincidentally-coupled side effects and verify test comments:** if another step in
   the test already produces the same end state (e.g., a commit bumping a shared counter, masking
   whether a local invalidation ran), split or adjust the test so only the guard under test can
   satisfy the assertion. Check every comment explaining what a test block proves against what
   actually fails under its mutant — never leave a comment advertising coverage that holds only via
   a coupled side effect or a separate white-box assertion.
4. **Run targeted `cargo nextest` on each mutant:** edit the source in place (never restore via
   mtime-preserving `cp -p` / `Copy-Item`, which lets Cargo skip recompilation), confirm the target
   test fails for the expected reason, then revert and confirm green. Build mutants in a scratch
   worktree only with a `CARGO_TARGET_DIR` of its own: Cargo names a workspace member's artifacts
   by its path within the workspace, so worktrees sharing a target directory share them, and a
   mutant built in one can pass as fresh in the other.
5. **Triage every surviving mutant immediately:** a green suite under a broken guard proves a
   diverted path (#10), a single-point blind spot (#9), or dead code. Fix the test or
   remove the dead code before committing. When an inner wait's mutant survives because an
   outer `timeout_at` carries the same deadline, record the inner wait as defensive in a comment
   naming the outer guard, or pin it with a test that reaches it without the outer guard.

## Quick ripgrep sweep

Scope to changed test files or affected crate directories (never rely on grep alone for #1/#2/#10 —
read the setup and assertion sides):

```powershell
rg -n "#\[ignore\]|assert!\(true\)|\.len\(\) >= 0|>= 0usize" mssql-tds mssql-rs mssql-odbc mssql-py-core mssql-mock-tds mssql-sqlcmd
rg -n "assert!\([^;]*\.is_some\(\)\)|assert!\(![^;]*\.is_empty\(\)\)" mssql-tds mssql-rs mssql-odbc mssql-py-core
rg -n "let _ = |if let Err\(_\)|\.ok\(\);|unwrap_or\(None\)|unwrap_or_default\(\)|unwrap_or_else\(\|_\|" mssql-tds\tests mssql-rs\tests mssql-odbc\tests mssql-py-core\tests mssql-mock-tds\tests
rg -n -U "\.ok\(\)\s*\.is_(none|some)\(\)|\.ok\(\);\s*\n\s*assert!\([^;]*\.is_(none|some)\(\)" mssql-tds mssql-rs mssql-odbc mssql-py-core mssql-mock-tds
```

## Validate

- Every flagged test uses an independent oracle or has an explicit justification comment.
- Every load-bearing guard in the diff was falsified per the Falsification protocol above: breaking
  it turned the target `cargo nextest` run red for the right assertion, and reverting restored green.
