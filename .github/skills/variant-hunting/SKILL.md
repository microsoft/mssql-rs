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
     and `empty_eom_delay`).
   - **Cross-path / sibling features:** same encoder, framing, cancellation, or error-mapping path
     used by another request type or another crate (`mssql-tds`, `mssql-odbc`, `mssql-py-core`,
     `mssql-js`, `mssql-rs`, `mssql-sqlcmd`).

2. **Enumerate the candidate list.** Write down every uncovered point on that axis and every
   sibling consumer sharing the mechanism (track in session `todos` if the sweep is large).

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
