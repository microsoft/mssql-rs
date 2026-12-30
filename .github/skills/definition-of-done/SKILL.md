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
- **"A check that never runs."** A new test target, script test or customization file protects
  nothing until a CI step runs or validates it. Name that step, and have a pipeline test assert
  that the step lists the target. Two quieter forms: a step added to a template branch no caller
  selects (an `${{ if eq(parameters.osType, 'Linux') }}` arm that no pipeline passes) — name the
  caller that selects it — and a CI filter such as `-E 'test(…)'` narrower than the tests the
  target declares, so the rest of the target runs nowhere.
- **A gate that cannot fail.** A gate whose failure path no test executes may never fail: give
  each gate a test that drives it to its failure. A gate that reads a cost through one of several
  counters of different scope cannot fail on a cost its counter does not see: name, for each
  workload class, the counter whose scope holds the cost, and record it with each measurement. A
  recorded provenance field (toolchain, version, commit) guards nothing until something compares
  it to its pin. A shell gate without `set -e` runs on past a failing step, and even under
  `set -e` a failure inside a `cd dir && cmd && cd ..` list is ignored and leaves the later checks
  in the wrong directory: run each step in a subshell, `(cd dir && cmd)`, under `set -e`, and test
  the gate with each step failing in turn. Repository state read from a checkout copied from
  another OS goes through that OS's git config: `core.filemode`, `core.autocrlf` or symlinks can
  make a clean head read as dirty, so test such a check against a scratch repository carrying the
  foreign config. A check that reads back what its own step just wrote, through the channel that
  wrote it, verifies the write and cannot fail: read what the consumer reads instead, such as the
  registry view a loader uses or the path it resolves.
- **"Passes" without evidence.** A check claimed as passing cites its exit code from a full,
  unfiltered log run on the final head. A filtered run, a run on an earlier commit, or a
  remembered result is not evidence. A green CI run is evidence only for the steps it executed:
  before citing one, check its `Build.Reason` and its skipped steps. Manual runs of the
  PR-validation pipeline (definition 2267) skip every step that
  `.pipeline/templates/build-template.yml` and `.pipeline/templates/validation-stages.yml`
  condition on `eq(variables['Build.Reason'], 'PullRequest')` — format, clippy, the workspace Rust
  tests and their coverage, and ODBC Miri — so back those claims with full local logs. A pass that
  needed a retry is not a pass: nextest's retries (the `ci` profile in `.config/nextest.toml`
  allows 5) turn a real failure into FLAKY. Name the cause of every FLAKY test before calling it
  flaky, and back a live suite with a parallel run at `--retries 0`. Keep PR-description
  validation and coverage figures current across every merge or push: a SHA, build, or coverage
  table left on an older head misstates what covers the live diff. *Audit question:* does every
  validation and coverage figure presented as current match the live head? After each push,
  compare every cited commit SHA, CI build, and coverage header in the PR description against the
  live head and refresh any stale entry (or mark historical records explicitly as superseded).
- **Docs and scripts naming what does not exist.** Every command, flag, test target and link
  anchor a changed doc, README or script names is executed or resolved at that commit. A command
  labeled as one tool that runs another, a target that a later change adds, and a link to an entry
  that lands later are defects, not notes. Check a command by running it, or its `list` or
  `--help` form when it needs a server: resolving its names passes a command that is missing its
  subcommand. Counts and measurements name the revision they were measured at.
- **One transport standing in for all.** A feature that runs over several transports — TCP, named
  pipes, shared memory, strict TLS (TDS 8) — has a test leg on each (plaintext after login and
  TLS, where both apply), or a named gap tracked as an issue. A change to packet framing, write
  batching or a transport also runs its live tests over named pipes. On a developer machine,
  LocalDB gives a local named-pipe leg, plaintext only, so it is no TLS evidence: point the live
  suite's data source at `(localdb)\MSSQLLocalDB`.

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
5. **Run all applicable repo gates**, and record each one's exit code from its full log on the
   final head:
   - Workspace + `mssql-py-core` + `mssql-mock-tds-py` formatting: `.\scripts\bfmt.ps1` (or `./scripts/bfmt.sh`)
   - Workspace + `mssql-py-core` + `mssql-mock-tds-py` lint: `.\scripts\bclippy.ps1` (or `./scripts/bclippy.sh`)
   - Workspace tests: `cargo btest` or targeted `cargo nextest run -p <crate>`
   - Binding suites when touched: `mssql-js` (`yarn build`, `yarn test`, `yarn lint`,
     `yarn format:check`), `mssql-py-core` (`./dev/test-python.sh` / `pytest`), `mssql-odbc` e2e
     (`mssql-odbc/tests/e2e/run_e2e.sh`).
6. **Sync docs and PR checklist.** Update user-facing READMEs or guides only when behavior or
   limitations changed, and ensure every checked validation item reflects an actual run. Execute
   or resolve every command, target and anchor a changed doc names. When a
   change alters a caching, ownership, or layout invariant, re-read the entire enclosing section of
   any affected design doc (not just keyword grep hits) and audit sibling `///` doc comments in the
   touched modules so adjacent bullets and comments cannot contradict each other. When a change
   alters which crates or files a check script, hook or alias covers, grep for every doc describing
   that scope and update it. A package
   README's inventories (its module table, features, limitations and future work) change with the
   public surface: list each public module a change adds, and drop the future work it delivers.

## Validate

- Every enumerated sub-item and edge lands in outcome 1, 2, or 3 — none is silently partial or
  panicking on input.
- Every outcome-1 item has a concrete verified observable; wire elements include fixed-bytes tests.
- Every claimed deferred/remaining item was re-verified against the current tree.
- Every new test target, script test and customization file names the CI step that runs or
  validates it, on a template branch some caller selects, under a filter that covers it, and in a
  workflow whose PR path triggers still fire when a PR changes only those guarded files.
- Every gate's failure path is executed by a test, and every recorded provenance field is
  compared to its pin.
- Every command, target, link anchor, and specific ledger or reference entry a changed doc or
  script names resolves at that commit; embedded doc scripts match their advertised runtime floor,
  docs point to manifest sources of truth instead of copying untested version literals, skills
  referencing host-specific sub-agents or tools name a fallback, feature-specific crate
  instructions land with (not ahead of) the feature they describe, and every count or measurement
  names its revision.
- Every rule added to a multi-branch skill or instruction is scoped to its applicable branches in
  both the body and `Validate` without contradicting sibling branches; conditional requirements
  state their trigger rather than using a discretionary label such as `optional`, and rules with
  `or`-joined triggers pair each obligation explicitly with its own trigger (verified against an
  existing single-purpose skill or instruction so unrelated clauses are not imposed).
- In any changed skill or instruction, each boundary or routing responsibility it takes on is
  explicit: when it bounds edits, it defines its editable path allowlist and states which companion
  or other guidance files stay read-only; when it routes ownership, it uses or points to the
  guidance-home table in [`address-review-feedback`](../address-review-feedback/SKILL.md) step 5;
  and when it gates delivery on checks defined in a CI workflow, it points to the authoritative CI
  workflow(s) rather than leaving them unnamed or duplicating workflow commands.
- Every transport and encryption mode the feature runs over has a test leg, or a named gap.
- All relevant format, clippy (`-D warnings`), and test gates pass, each with its exit code from a
  full log on the final head.
