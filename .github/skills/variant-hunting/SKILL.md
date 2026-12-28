---
name: variant-hunting
description: After fixing a bug (or as a targeted sweep), hunt the same bug class across the other
  points of its shape, scale, and cross-path space and across sibling features sharing the same
  mechanism — verify coverage, probe uncovered points against live SQL Server or mssql-mock-tds,
  and pin gaps as permanent tests or fixes.
---

# Variant Hunting

Bugs in a TDS/SMP driver rarely live at a single isolated point. Shared encoders, packet writers,
token parsers, and FFI converters mean a bug in one consumer predicts the same class in sibling
consumers or other values of the same axis. [`harvest-lesson`](../harvest-lesson/SKILL.md) pins
the original instance; variant hunting proactively sweeps its neighbors before users hit them.

## When to use

- Immediately after fixing a bug that slipped past existing tests because coverage was
  honest-but-narrow ([`audit-test-honesty`](../audit-test-honesty/SKILL.md) smell #9).
- When a bug lives in a shared mechanism across `mssql-tds` (SQLBatch ↔ RPC ↔ prepared ↔
  BulkCopy ↔ TVP ↔ cursor; short in-buffer ↔ multi-packet flushed; sync ↔ async)
  or across sibling bindings (`mssql-odbc`, `mssql-py-core`, `mssql-js`, `mssql-rs`).
- During a sweep of a feature whose test suite uses homogeneous minimal fixtures.

## When NOT to use

- A genuine one-off typo with no shared mechanism or value-space dimension.
- As a substitute for fixing the original bug first.

## Steps

1. **Classify the undertested axis.** Name the variable existing tests held constant:
   - **Shape / value-space:** flag or variant tested at one value (e.g., nullable vs `NOT NULL`,
     empty vs non-empty, `NULL` vs typed `NULL`, fixed-length vs PLP/MAX, `float32` vs `float16`):
     - *Snapshot/restore state:* cross initially absent vs pre-existing state (including
       pre-existing but empty, so existence is recorded separately from content), missing vs
       present values, each stored value type (including forms a convenience reader rewrites,
       such as expandable strings), and sibling entries that cleanup must preserve.
     - *Fixed-width and length-prefixed blocks:* for fixed-width options, headers, or TLV fields
       of spec length `N`, cross lengths `0`, `N - 1`, `N`, and `N + 1` (both fitting inside the
       buffer and overrunning its end) rather than holding the declared length at `N`; for
       a header read while it may still be arriving, cross splits before and after the byte
       that completes each field a check reads, not only a whole header; for
       sequential or nested length-prefixed sub-blocks, cross declared length `0` with trailing
       valid bytes, a length shorter than the inner field, and a length overrunning the outer
       buffer.
     - *Omission sentinels:* cross omitted, explicitly empty, and nonempty input on every request
       where zero length can change the operation's meaning, including public bindings that
       can pass those forms through.
     - *UTF-16 wire strings and token bodies:* cross `max` BMP units, `max + 1` BMP units, and
       supplementary surrogate-pair strings whose scalar count fits `<= max` while their UTF-16
       code-unit count exceeds `max`. Take `max` from what SQL Server accepts, not from the
       width of the length prefix, and also cross any count that equals an in-band flag the
       receiver reads at the same position.
     - *Peer request headers, `TYPE_INFO`, and parameter decoders:* cross `ALL_HEADERS`
       sub-header types/lengths/bounds, valid boundary enum/ID values, identifier limits (BMP
       and supplementary characters), metadata maxima, and discrete nullable-type widths against
       out-of-range values (paired with both NULL and short valid payloads), mismatched non-NULL
       value lengths, parameter `StatusFlags` (`fDefaultValue` on direct and raw-fallback lookup
       arms, `fEncrypted`), unpaired UTF-16 surrogates vs odd byte counts in unused Unicode
       parameters, in/out handle lifecycle replacement, malformed trailing parameters after valid
       leading ones, and trailing batch/suppression flags (`BatchFlag`, `NoExecFlag`), verifying
       malformed inputs return a distinct parse error without mutating state rather than a
       lookup-miss response.
     - *Parameterized completion-token emitters and dispatchers:* cross every error branch
       (leading and terminal, first-set and following-set) with every completion-token context
       (such as batch `DONE` vs procedure `DONEINPROC`).
     - *Terminal-token consumers:* cross every token kind and status an acceptance check admits
       (`DONE`, `DONEPROC` and `DONEINPROC`, with and without `RPC_IN_BATCH`), not only the
       canonical one, and assert each records what the canonical one does: a fact recorded
       elsewhere, such as by a parser, may cover only some of them.
   - **Scale / threshold:** trivial fixture hiding a threshold (e.g., payload below vs above
     `PacketWriter` `max_payload_size`, 2 packets vs 15+ packets, 3 bulk rows vs thousands).
     Cross declared input totals with per-call truncation or code-unit rounding:
     exact, short and excess application bytes can differ from retained payload bytes.
     For token insertion, test the final header-inclusive size below, at and above the peer's
     advertised limit, not only the wire field's numeric range. Include an oversized output
     buffer whose serialized length field has wrapped. For length-prefixed tokens whose test
     builder auto-computes the outer length from the inner body, vary the outer length
     independently (`0`, short, `expected - 1`, `expected + 1`) against a valid inner body plus a
     trailing sentinel byte, test malformed inner lengths whose sum still equals `expected`, and
     pair a valid outer length with an oversized inner length (`expected + 1` with a trailing
     sentinel and `u8::MAX` with no extra bytes) asserting rejection before payload bytes are read.
   - **Canonical representation:** compare observed options with normalized expectations across
     accepted spellings (including case and separators), not only the spelling used by CI.
   - **Cross-path / sibling features:** same encoder, framing, cancellation, or error-mapping path
     used by another request type or another crate (`mssql-tds`, `mssql-odbc`, `mssql-py-core`,
     `mssql-js`, `mssql-rs`, `mssql-sqlcmd`). Harnesses that share a measurement mechanism are
     siblings (such as `mssql-tds-bench` and `mssql-odbc-bench` when they collect timing,
     telemetry, or SQL Server counters per timed second): a fix to how or where one reads a
     counter or brackets a window is checked in the other. Shared-fixture changes also require
     enumerating existing consumers, including ignored end-to-end tests selected by CI, not
     just new unit or token-level tests. Include isolated runner fixtures that stage sibling
     scripts, and diagnostic/cache selectors that reconstruct the same authentication target.
     Cross explicit and derived inputs through the consuming entry point, not just its converter.
   - **Exit kind:** every way out of the operation besides success — a server error after the
     final DONE, an early server error, a client failure after admission but before the send,
     drop or cancellation at each `.await`, and timeout. State acquired on the way in must be
     restored on each. A failure after the token that ends a request was read, while its framing
     tail is still pending, is an exit of its own: the request has ended even though the read
     failed. If sibling operations drain unread results before sending, inject a drain error at
     each entry point and assert the original diagnostic and unchanged server state. Cross the
     drop with each state the call can hold at that `.await`, such as an open result set, a
     parked drain before dispatch, a parked write, or a pending reply after dispatch, not only
     with calls that start a command. For a parked drain, assert both connection retirement and
     that the new request never reaches the peer.
     When a read failure retires a connection, test that retirement also prevents every
     follow-up request path from using the still-open transport; "known dead" alone is not a
     guard if a sender writes before checking liveness. Use a real local transport with a
     trailing valid response token, then try each direct-send follow-up path.
     Internal timeout or cancel-token arms inside a helper do not exercise external future drop:
     when post-`.await` logic reconciles a side effect the callee may have committed before
     returning `Pending`, cross external poll-then-drop before and after commit across every send
     variant (non-final, final, header-only, abort/ignore) and direct owner drop without detach.
     For cancellation futures that commit an out-of-band cancellation packet before awaiting its
     acknowledgement, cross poll-then-drop after commit with re-entry into every cancellation and
     outbound send path (same-path and cross-path) while the first acknowledgement is queued,
     asserting rejection, zero duplicate wire bytes, and connection retirement.
     For callers that soften per-item errors, cross conversion and internal
     failure with single-item, partial, empty and already-exhausted paths.
   - **Teardown entry point:** cross graceful close, abort, owner drop and failure with active
     and idle work. Can detachment make later cleanup ineffective, or a caller mask a missing
     cleanup? Assert shared state at each boundary before the fallback runs, even after I/O
     failure, and remove each guard independently.
   - **Shared-transport death propagation:** when multiple logical handles share one background I/O
     driver, cross both peer EOF and sibling retirement against an untouched handle across every
     cached (non-probing) and live liveness predicate before that handle attempts I/O, and cross a
     per-session peer close with every send path (idle, credit-wait, queued start refused at stamp,
     continuation, and client request) asserting local dead marking without retiring siblings.
   - **Configuration cross-product:** each knob acting on the same response or frame path
     combined with every other one (delays with close-after, split output with a held
     end-of-message, stalls with a server close). A knob verified alone says nothing about its
     combinations. Transport kind is also a knob for any rule on what one write or read may hold,
     such as coalescing or frame and record boundaries (see **Transport** below). A charge to a
     deadline is a knob too: cross each charge source (admission, recovery, a lock wait) with each
     path that carries it and with each point the clock starts (before the wait, after it, none). A
     template or function parameter tested only at its default is a knob too: change it and
     ask whether every guard, pattern or path that depends on it follows.
   - **Every emitting site:** each place that writes to the wire or the peer, timers and
     background tasks included, in every state (open, closing, after its own close, after an
     error).
   - **Interleaving / concurrency:** a sibling request, cancellation, reconnect or peer data landing
     between a check and the action that relies on it (an await between them, such as a credit
     wait, reopens the window), and a hook installed after the event it observes
     may already have fired. Another test on the same server counts too: nextest runs tests in
     parallel, so a test that reads shared server state, such as a catalog or tempdb's temporary
     objects, can block or deadlock (Msg 1205) with another test's DDL. The `system_health`
     session's `xml_deadlock_report` names the resource.
   - **Executor / runtime:** a process-wide object (a cache, credential, client or pool) that
     owns runtime-bound async state (a pooled connection, a spawned task, a timer) is used from
     every caller's runtime, not only the one that created it. Cross a second consumer on its own
     `current_thread` runtime while the first runtime is idle, and a drained or dropped first
     runtime. A queue that tears down many owners serially is the same axis for teardown: cross
     one owner whose teardown blocks with a later idle owner that must still be reclaimed.
   - **Recovery / generation:** cross the attempt limit with a deadline that prevents the
     first attempt, rules out the next interval or interrupts the final attempt. Compare
     the full diagnostic sequence with actual retry exhaustion. Cross best-effort cleanup
     with failure before admission
     (including unwrapped login errors) and after dispatch. Count logins and commands
     and check which diagnostic and handle survive. Check recovery triggered by the call itself or by a sibling in between,
     and state captured under the old connection generation reused afterwards.
   - **Mode switch inside the call:** a call that itself flips a process-wide mode, such as lazy
     initialization installing a sink, runs its remainder under the branch picked before the
     switch. Test the call that performs the switch, from the off state in a fresh process, not
     only calls before and after it.
   - **Thread and process teardown:** a call from a thread-local destructor or an `atexit`
     handler, under each cleanup order a host uses there (explicit child-first frees, handles left
     for the parent's free, and each state whose release needs a round trip through a dependency's
     runtime, such as unread results and server-side prepared handles), and a guard or entered
     span held in a thread-local across teardown.
     Follow it with a fresh thread: dependency thread-local storage can pass to the next thread
     that reuses the id. Destructors run in reverse registration order, so register the holder at
     each position between the teardown sentinels or guards and assert that position from inside
     the holder: each one decides which state is already gone when it drops. Also cover a thread
     whose first use comes after teardown, with state other code registered there before it
     (std's thread handle), and host callbacks that run after the runtime's own cleanup:
     pthread-key destructors on Linux, and `atexit` handlers on macOS, whose `exit` destroys
     thread-locals first.
   - **Transport:** TCP, named pipes, shared memory and strict TLS (TDS 8) are each a distinct
     path for framing, timeouts, recovery and data-source resolution. A feature verified over one
     says nothing about the others. For TLS I/O wrappers, probe installation at both immediate
     TLS and negotiated upgrade; verify the wrappers left behind after login-only TLS. A rule on
     what one write or read may hold (such as coalescing
     or frame and record boundaries) is keyed on the transport kind, not on TLS alone: TCP is a
     byte stream, while SQL Server reads each TLS record, and each message on its message-type
     named pipes, as one unit. Shared memory and LocalDB both connect over named pipes. The
     transport kind includes every wrapper the stream can still be in when the rule applies: the
     TDS 7.4 TLS-over-TDS wrapper, for example, stays after login-only TLS. Encryption is its own
     dimension: on each transport, plaintext after login and TLS are distinct paths. The
     environment can override what a test asks for:
     a server that forces encryption runs `PreferOff` over TLS (the Linux and ARM CI legs mount
     `conf/mssql.conf`, which sets `forceencryption = 1`), and the connection provider connects
     LocalDB with `PreferOff` whatever is requested (`tds_connection_provider.rs`), so LocalDB
     always runs plaintext.

2. **Enumerate the candidate list.** Write down every uncovered point on that axis and every
   sibling consumer sharing the mechanism (track in session `todos` or a scratch checklist if the
   sweep is large).

3. **Check coverage, then probe against a real oracle.**
   - Grep existing tests first so you do not duplicate already-covered cases.
   - Probe each uncovered candidate against live SQL Server (when testing server acceptance) or
     `mssql-mock-tds` / fixed-bytes wire oracles (when testing protocol handling). Never trust a
     self-referential offline round-trip to prove SQL Server accepts a wire shape.

4. **Triage every outcome — keep all work:**
   - **Probe passes (coverage gap):** keep it as a clean, permanent regression test (do not discard
     passing probes).
   - **Probe fails (real bug):** fix it and run [`harvest-lesson`](../harvest-lesson/SKILL.md), or
     if out of scope for the current PR, file a GitHub issue / ADO work item with the exact repro
     rather than leaving a silent `#[ignore]` fossil.
   - **Already covered:** note as not-a-gap and move on.

5. **Run validation.** Confirm all new/updated tests pass with `cargo nextest` (and relevant
   binding suites), plus `.\scripts\bfmt.ps1` / `.\scripts\bclippy.ps1`.

## Validate

- Every load-bearing point on the bug's axis and every sibling consumer of the broken mechanism
  was checked, not assumed.
- Passing probes became permanent tests; failing probes became fixes or tracked issues with repros.
- No homogeneous-fixture blind spot remains for the swept bug class.
