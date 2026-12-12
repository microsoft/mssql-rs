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
  BulkCopy ↔ TVP ↔ cursor; non-MARS ↔ MARS; short in-buffer ↔ multi-packet flushed; sync ↔ async)
  or across sibling bindings (`mssql-odbc`, `mssql-py-core`, `mssql-js`, `mssql-rs`).
- During a sweep of a feature whose test suite uses homogeneous minimal fixtures.

## When NOT to use

- A genuine one-off typo with no shared mechanism or value-space dimension.
- As a substitute for fixing the original bug first.

## Steps

1. **Classify the undertested axis.** Name the variable existing tests held constant:
   - **Shape / value-space:** flag or variant tested at one value (e.g., nullable vs `NOT NULL`,
     empty vs non-empty, `NULL` vs typed `NULL`, fixed-length vs PLP/MAX, `float32` vs `float16`).
   - **Scale / threshold:** trivial fixture hiding a threshold (e.g., payload below vs above
     `PacketWriter` `max_payload_size`, 2 packets vs 15+ packets, 3 bulk rows vs thousands, SMP
     flow-control window rollover, a MARS response ending with its final DONE in the EOM packet
     vs a payload-free EOM packet still owed after it — `SmpMockConfig::empty_eom_after_response`
     and `empty_eom_delay` — crossed with direct-session escape hatches that leave the session
     attached before a shared transaction request or carrier-guard wait).
   - **Cross-path / sibling features:** same encoder, framing, cancellation, or error-mapping path
     used by another request type or another crate (`mssql-tds`, `mssql-odbc`, `mssql-py-core`,
     `mssql-js`, `mssql-rs`, `mssql-sqlcmd`). Harnesses that share a measurement mechanism are
     siblings (such as `mssql-tds-bench` and `mssql-odbc-bench` when they collect timing,
     telemetry, or SQL Server counters per timed second): a fix to how or where one reads a
     counter or brackets a window is checked in the other. Under MARS, also cross every
     batch-local getter (database, language, character set, collation, derived code page),
     command-boundary environment refresh (including pre-send narrow-parameter validation,
     encoding on retained leases and direct-session handles, and non-duplication when an outer
     admission wrapper's probe was invalidated), and post-release completion/output
     methods on every handle (request, lease, admitted and idle primary) with a sibling's
     completed environment switch, copy-back resync, automatic session release, and a local
     uncommitted switch.
   - **Exit kind:** every way out of the operation besides success — a server error after the
     final DONE, an early server error, a client failure after admission but before the send,
     drop or cancellation at each `.await`, and timeout. State acquired on the way in must be
     restored on each. Cross the drop with each state the call can hold at that `.await`, such
     as an open result set or a parked write, not only with calls that start a command.
   - **Configuration cross-product:** each knob acting on the same response or frame path
     combined with every other one (delays with close-after, split output with a held
     end-of-message, stalls with a server close). A knob verified alone says nothing about its
     combinations. Include server defaults that can match a live fixture's selected setting:
     test both matching and different defaults and assert the resulting settings differ.
     Transport kind is a knob for any rule on what one write or read may hold,
     such as coalescing or frame and record boundaries: TCP is a byte stream, while SQL Server
     reads each TLS record, and each message on its message-type named pipes, as one unit.
     Shared memory and LocalDB both connect over named pipes. A charge to a deadline is a knob
     too: cross each charge source (admission, recovery, a lock wait) with each path that
     carries it and with each point the clock starts (before the wait, after it, none).
   - **Every emitting site:** each place that writes to the wire or the peer, timers and
     background tasks included, in every state (open, closing, after its own close, after an
     error).
   - **Interleaving / concurrency:** a sibling request, cancellation or reconnect landing between
     a check and the action that relies on it, and a hook installed after the event it observes
     may already have fired. Include a sibling transaction beginning between shared admission
     and a later decision to end a transaction; assert the sibling's transaction is not ended.
     Also cross unread result draining with transactions ended by the batch tail and with each
     transaction-completion operation; assert whether a transaction request was sent.
     Include same-handle re-entry while a handle holds a shared barrier guard or parked streamed
     operation across caller-driven steps: every `&self` and `&mut self`
     entry point acquiring the exclusive side of that barrier or starting another command on the
     same session must reject immediately instead of self-deadlocking. Another test on the same server counts too: nextest runs tests in
     parallel, so a test that reads shared server state, such as a catalog or tempdb's temporary
     objects, can block or deadlock (Msg 1205) with another test's DDL. The `system_health`
     session's `xml_deadlock_report` names the resource.
   - **Recovery / generation:** recovery triggered by the call itself or by a sibling in between,
     and state captured under the old connection generation reused afterwards (including physical
     connection IDs, connection traces, and negotiated feature/transport settings read on an idle
     primary or checked by connection-affinity RPCs).
   - **Transport:** TCP, named pipes, shared memory and strict TLS (TDS 8) are each a distinct
     path for framing, timeouts, recovery and data-source resolution. A feature verified over one
     says nothing about the others. A rule on what one write may hold is keyed on the transport
     kind, not on TLS alone. The transport kind includes every wrapper the stream can still be in
     when the rule applies: the TDS 7.4 TLS-over-TDS wrapper, for example, stays after login-only
     TLS. Encryption is its own dimension: on each transport, plaintext
     after login and TLS are distinct paths. The environment can override what a test asks for:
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
