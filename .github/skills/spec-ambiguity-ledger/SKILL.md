---
name: spec-ambiguity-ledger
description: Consult and maintain docs/protocols/spec-ambiguities.md — a section-keyed ledger of
  places where [MS-TDS] or [MC-SMP] is unclear, underspecified, or disagrees with real SQL Server
  or reference-driver behavior. Use BEFORE implementing a protocol section (to avoid known traps)
  and WHEN resolving a spec-vs-server discrepancy empirically.
---

# Spec Ambiguity Ledger

`[MS-TDS]` and `[MC-SMP]` define the wire protocol, but real SQL Server behavior is the final
authority. Some spec sections are silent, ambiguous, or contradicted by what SQL Server actually
accepts or emits. [`docs/protocols/spec-ambiguities.md`](../../../docs/protocols/spec-ambiguities.md)
captures those verified traps keyed by section number so future contributors do not repeat the same
debugging loop.

## When to use

1. **Consult (before implementing a protocol section):** `grep` the section number in
   `docs/protocols/spec-ambiguities.md` before writing parser, serializer, or framing code.
2. **Record (when resolving an ambiguity):** add an entry once you have empirically verified:
   - spec prose that does not pin down exact wire bytes or framing edge cases,
   - real SQL Server behavior that contradicts a literal reading of the spec, or
   - reference-driver behavior (`msodbcsql`, `Microsoft.Data.SqlClient`, `mssql-jdbc`) required for
     server interoperability where the spec is silent.

## When NOT to use

- The spec is clear and the bug was a misread or typo — fix it without adding a ledger entry.
- A crate-internal design choice with no spec ambiguity — document it with a normal *why* comment.
- A test-gap or technique lesson unrelated to spec ambiguity — use
  [`harvest-lesson`](../harvest-lesson/SKILL.md) (use both when a hard bug was caused by a spec
  ambiguity).

## Steps — consulting before implementation

1. Find the section number in `docs/protocols/.local/section-index.md` (when present locally) or
   the official `[MS-TDS]` / `[MC-SMP]` specs linked in
   [`docs/protocols/README.md`](../../../docs/protocols/README.md).
2. `grep` that section number in `docs/protocols/spec-ambiguities.md`.
3. Implement to the recorded resolution and inspect its pinned tests as a reference.

## Steps — recording an entry

1. **Verify empirically first.** Confirm against live SQL Server (e.g. `dev/dev-launchsql.sh` +
   integration test) and/or reference-driver source (`msodbcsql`, `Microsoft.Data.SqlClient`). Never
   record guesses or cite a reference-driver file, symbol, line number, or server emission from
   memory: directly inspect every cited source (exact `file:line`) or empirical trace before
   recording it, and state explicitly when an entry rests on reference-driver code rather than a
   live SQL Server wire capture.
2. **Add an entry** to `docs/protocols/spec-ambiguities.md` using its template:
   - *What the spec says / leaves open*
   - *What really happens*
   - *Resolution (what we do)*
   - *Authoritative source* (live SQL Server test/capture and/or reference-driver `file:line`)
   - *Pinned by* (exact `mssql-rs` source location + test name(s))
   Keep entries sorted by doc (`MS-TDS`, then `MC-SMP`) and section number, and mirror the one-line
   resolution in the `## Index` table.
   When an entry cites sibling message or token subtypes as equivalent in layout or handling,
   cross-check every named sibling against both the normative spec table (not a contradictory prose
   note) and the crate's existing parser branch for that subtype so the ledger never contradicts
   the table or recommends inverting an existing parser.
3. **Pin with an independent-oracle test** per [`protocol-to-tests`](../protocol-to-tests/SKILL.md)
   — a fixed-bytes unit test plus an integration test when live server behavior is involved.
4. **Cite at the fix site** per [`spec-cited-comments`](../spec-cited-comments/SKILL.md), naming
   `docs/protocols/spec-ambiguities.md` when the behavior is non-obvious from the spec alone.
5. **Land in the same change** as the code fix and test.

## Validate

- The entry cites an authoritative empirical or reference-driver source — no speculation; every
  cited file, symbol, and line number was directly inspected, and any claim without a live SQL
  Server capture says so explicitly.
- Each case the resolution lists is pinned by at least one test that fails under the wrong
  (spec-literal) reading, and every `Pinned by` test name is paired with the exact file path that
  defines it (never attributed to a sibling implementation file or an unscoped group parenthetical).
- The section number matches the `[MS-TDS]` / `[MC-SMP]` specification (verified via
  `docs/protocols/.local/section-index.md` when present) and the index row matches the entry.
- Every sibling subtype cited in an equivalence claim matches both the normative spec table and
  the crate's existing parser branch.
- The fix site cites both the section and the ledger where non-obvious.
