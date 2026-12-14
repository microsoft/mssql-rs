# Phase 6: atomic Python per-cell migration - decision needed

Status: **RED / blocked, documentation only**. Refs microsoft/mssql-rs#1032.
This phase does not implement or release the Python migration. In particular,
`convert_row` and `PythonBulkRow::Converted` still exist. No partial live-row
migration, alternate converter, stream wrapper, or GIL behavior change is shipped.

## Content stack

Foundation #1033 -> binary PLP #1034 -> text/XML #1035 -> async/cancel #1036
-> phase 6. The fork branch `bulk/phase6-python-per-cell` starts at
`bulk/phase5-async-cancel` (`faf0826f6382596383bdc86ced76cc851fdbc51d`).
All upstream draft PRs target `main`; dependencies are content-stacked in the
fork, not upstream base branches. Review this phase relative to phase 5.

## Verified blockers

| Gate | Evidence and consequence |
| --- | --- |
| Published common async/cancellation engine | #1036 publishes only a decision document. Its tested 15-file runtime patch is preserved separately, not present on this branch. Python must not invent another engine to work around this publication blocker. See [phase 5](bulk-phase5-publication-decision.md). |
| Vector representation | `mssql-py-core/src/cursor.rs` looks ahead and snapshots converted rows while inferring incoming vector representation. Removing snapshots while retaining those row references would change reused mutable producer values. An explicit descriptor contract or maintainer-approved deterministic representation is required before removing lookahead. |
| Atomic migration | `mssql-py-core/src/bulkcopy.rs` converts live rows through `convert_row`; `PythonBulkRow::Converted` retains complete converted rows. Migrating only the live arm leaves two conversion paths and fails proposal #1032. Both must be removed in one complete migration. |
| Compatibility and release | Releasing the GIL and observing cells sequentially changes mutation and failure timing. The proposal requires a designated breaking release unless maintainers explicitly approve earlier compatibility. This draft neither selects nor authorizes that release. |

## Concrete decision requested

Approve a vector descriptor contract resolved before row consumption, including
source-column mapping, vector dimensions and element representation, all-NULL
input behavior, validation errors, and whether existing inference is removed at
the breaking boundary. The recommended direction is explicit descriptors for
ambiguous vector inputs, rather than retaining row-wide snapshots. This is a
proposal, not an accepted public API or silent behavior change.

Publish and verify the complete phase-5 runtime snapshot through an authorized
exact-byte mechanism before integrating Python with it. Separately approve the
release boundary and mutation contract: submitted nested mutable values cannot
be changed until the current row finishes; producer reuse between rows remains
supported. No deployment, version bump, or API approval is implied by this draft.

## Completion gates for the replacement implementation

- One adapter handles live and vector-bearing whole-row tuples in destination
  wire order; remove `convert_row`, `PythonBulkRow::Converted`, and lookahead
  snapshots together. Shape checks must not convert the entire row.
- Detach synchronous network I/O; attach only for Python-dependent operations.
  No `Bound` value or GIL-held borrow crosses a network await. Preserve original
  exception identity, type, and traceback rather than returning EOF.
- Typed binary/text/XML cells reuse the same checked writer and cancellation
  engine. Buffer copies and large-string extraction must be bounded; no hidden
  whole-value transcoding or background producer queue.
- Test vector descriptors, all-NULL and mixed inputs, mappings, producer reuse,
  prohibited mutation/reentrancy, pending I/O, exception identity, cancellation,
  and per-cell memory scaling. Preserve already-committed batch semantics.
- Run Python-crate-local formatting, Clippy/build checks, and focused Python
  tests: the Python crate is excluded from the root workspace, so root checks
  alone cannot establish migration correctness.

## Evidence and honest limitations

The cited source was inspected at the phase-5 published head above. This phase
adds only this decision record; no Python runtime tests can validate a migration
that is not implemented. Rust formatting, Clippy, and focused writer regressions
on the inherited code are reported separately in the PR. They do not validate
Python migration, concurrency, bounded memory, or live-server behavior.
