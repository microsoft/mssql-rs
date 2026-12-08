---
name: definition-of-done
description: Drive a feature or track to completion before marking it done — enumerate every
  sub-item and deferred edge, then either implement and verify it or convert it into an explicit,
  tested error (never a silent no-op or "mostly works" partial). Use before calling any track
  complete or summarizing remaining/deferred work.
---

# Definition of Done

"Done" means every reachable path either performs the documented behavior or fails with a clear,
honest error, and each outcome is verified. A deferred edge is acceptable only when it is genuinely
out of scope or exotic **and** guarded at runtime by an explicit error — never a wrong value,
silent no-op, or panic on caller input.

## When to use

- Before marking a feature track, PR, or multi-step task complete.
- After landing the headline slice of a cross-crate feature (`mssql-tds` plus bindings) to sweep
  the remaining edges.
- Whenever you are about to write "deferred", "follow-up", "not supported yet", or "mostly works".

## When NOT to use

- Mid-slice while an individual vertical slice is still in progress (finish the slice first via
  [`tdd-protocol-slice`](../tdd-protocol-slice/SKILL.md)).
- An atomic one-file change with no sub-items or boundary edges.

## The three valid outcomes for every item

There is no "silently partial" bucket:

1. **Implemented + verified.** Performs the right behavior with a named, checked observable (a
   decoded value, exact wire bytes, SQLSTATE/error number, or end-to-end binding round-trip — not
   merely "tests pass").
2. **Explicit honest error.** For genuinely exotic/unsupported cases, returns a specific error at
   the boundary (`TdsResult::Err(...)`, ODBC `HYC00` vs `HY092`, Python/JS typed exception) — never
   a silent no-op, wrong answer, or `unwrap()`/`expect()`/`panic!`. Pinned by a test.
3. **Tracked next item + runtime guard.** Recorded in a GitHub issue or ADO work item with a
   written reason it is deferred, **and** guarded at runtime per outcome #2.

## Recurring traps in `mssql-rs`

- **"Advertises more than it delivers."** A surface looks functional on happy paths while violating
  its contract — for example, blocking work on the Tokio runtime inside an async API, returning
  `SQL_SUCCESS` on an ODBC setter while `SQLGet*Attr` returns `HY092` instead of matching, or
  silently ignoring a connection option rather than implementing or rejecting it explicitly.
- **"Present in `mssql-tds` ≠ reachable by users."** Wire support in `mssql-tds` (such as a
  `ClientContext` knob or feature flag) does not mean consumers in `mssql-rs`, `mssql-odbc`,
  `mssql-py-core`, or `mssql-js` can set and observe it end-to-end. Verify reachability through the
  public surface whenever a feature claims binding support.
- **Stale deferred lists (cite-on-claim).** Before stating in a PR description, summary, or handoff
  that item X is "still deferred" or "blocked", re-probe the current tree (`grep` code and tests).
  Never repeat a remembered deferral without verifying it against live code.

## Steps

1. **Enumerate the full surface.** List every sub-feature, option, token, attribute, type, and error
   path from the `[MS-TDS]` / `[MC-SMP]` spec ([`docs/protocols/README.md`](../../../docs/protocols/README.md)
   or `docs/protocols/.local/`), linked issue/work item, and
   reference driver. Add every edge you deferred (`TODO`, `FIXME`, `not implemented`, `deferred`).
2. **Probe each edge.** Check whether each edge already works, fails cleanly, or silently misbehaves
   against `mssql-mock-tds` or live SQL Server.
3. **Assign outcome 1, 2, or 3.** Bias toward outcome 1 for every common-usage path; reserve outcome
   2/3 for genuinely rare or scoped-out edges and add explicit boundary guards + tests.
4. **Verify observables and sweep tests.** Confirm each outcome-1 item checks a real observable and
   run [`audit-test-honesty`](../audit-test-honesty/SKILL.md) on new/changed tests.
5. **Run all applicable repo gates:**
   - Workspace + `mssql-py-core` formatting: `.\scripts\bfmt.ps1` (or `./scripts/bfmt.sh`)
   - Workspace + `mssql-py-core` lint: `.\scripts\bclippy.ps1` (or `./scripts/bclippy.sh`)
   - Workspace tests: `cargo btest` or targeted `cargo nextest run -p <crate>`
   - Binding suites when touched: `mssql-js` (`yarn build`, `yarn test`, `yarn lint`,
     `yarn format:check`), `mssql-py-core` (`./dev/test-python.sh` / `pytest`), `mssql-odbc` e2e
     (`mssql-odbc/tests/e2e/run_e2e.sh`).
6. **Sync docs and PR checklist.** Update user-facing READMEs or guides only when behavior or
   limitations changed, and ensure every checked validation item reflects an actual run. When a
   change alters a caching, ownership, or layout invariant, re-read the entire enclosing section of
   any affected design doc (not just keyword grep hits) and audit sibling `///` doc comments in the
   touched modules so adjacent bullets and comments cannot contradict each other.

## Validate

- Every enumerated sub-item and edge lands in outcome 1, 2, or 3 — none is silently partial or
  panicking on input.
- Every outcome-1 item has a concrete verified observable; wire elements include fixed-bytes tests.
- Every claimed deferred/remaining item was re-verified against the current tree.
- All relevant format, clippy (`-D warnings`), and test gates pass.
