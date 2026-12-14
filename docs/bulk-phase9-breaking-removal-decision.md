# Phase 9: breaking compatibility removal - decision needed

Status: **RED / blocked, documentation only**. Refs microsoft/mssql-rs#1032.
This draft removes no API, changes no package version, and authorizes no release.

## Content stack

`bulk/phase9-breaking-removal` follows `bulk/phase8-async-python` in the fork.
Order: foundation #1033 -> binary #1034 -> text/XML #1035 -> async/cancel #1036
-> atomic Python #1037 -> Arrow/TokenRow phase 7 -> async Python phase 8
-> this phase. Every upstream draft targets `main`; content dependencies are
recorded explicitly, without creating upstream branches.

## Why runtime removal is blocked

| Requirement | Published state and consequence |
| --- | --- |
| Complete shared async/cancellation engine | Phase 5 contains only a publication-decision document. The tested runtime patch is preserved separately and is not an available dependency. |
| Atomic Python migration | Phase 6 is decision-only. `convert_row` and `PythonBulkRow::Converted` have not been removed. They cannot be postponed to a later cleanup after declaring this breaking migration complete. |
| Adapter convergence | Phase 7 must be evaluated against its actual implemented scope; Rust-only borrowing does not establish complete Python or async convergence. |
| Release and notice window | Proposal #1032 specifies a designated breaking release no earlier than two published feature releases after deprecation. Draft PRs and migration guidance are not published feature releases; this stack establishes no completed notice window. |
| Raw-extension policy | Maintainers must choose removal or a constrained replacement that cannot bypass checked cells/framing. Unrestricted raw access cannot coexist with a universal checked-invariant guarantee. |

## Current behavior intentionally preserved

`BulkLoadRequest::send` retains `TokenRow` values until `finalize`; dropping the
request before finalization sends nothing. Changing `send` to perform network
I/O would break that contract rather than merely reduce memory. The facade
remains retained-input compatibility, not bounded streaming.

`StreamingBulkLoadWriter::packet_writer` and `write_raw_bytes` remain legacy
escape hatches. Raw access opts the current row out of checked ordinal/count
validation. They do not clear an earlier latched failure, but their existence
means universal validation is not currently guaranteed.

The runtime Rust crates and Python distribution inspected for this stack remain
at 0.6.0. This document does not select a future version or silently treat a
breaking change as a patch release.

## Concrete decisions requested

Select the coordinated Rust/wheel breaking release and identify the two actual
published feature releases constituting the notice window. Approve the complete
phase-6 descriptor/mutation/failure-timing contract. Choose removal of raw writer
access or review a constrained replacement; retaining unrestricted access is not
an option under a universal-invariant claim.

The recommended default is to remove the unrestricted raw methods at the
approved boundary and migrate callers to checked ready/typed-source methods.
Removing the buffered request lifecycle requires documented whole-operation
replacement examples, not an implicit change to its old `send` side effects.
No such removal is executed by this draft.

## Completion gates

- Publish and verify the full runtime dependencies and the atomic Python
  migration; do not credit documentation-only predecessors as completed code.
- Preserve the compatibility APIs and tests throughout the approved notice
  window; record the actual releases rather than inferring them from PR dates.
- In the breaking change, remove/restrict raw bypass and remove buffered
  lifecycle entry points plus directly dependent exports, examples, docs, and
  compatibility-only tests. Do not remove the ordinary ready `TokenRow` adapter.
- Add compile-fail/API tests proving removed raw bypass cannot be invoked, and
  regression tests proving every retained in-tree adapter uses checked cells.
- Coordinate versioning, migration notes, Rust and Python release artifacts,
  transaction/error behavior, and downstream fixtures. Validate runtime and
  Python-crate-local suites before claiming completion.

## Evidence and limitations

This is a decision record, not an implementation or a release. Existing raw and
buffered APIs intentionally remain callable. No universal bounded-memory or
checked-invariant guarantee, completed deprecation window, migration test pass,
or live-server/performance result is claimed. The PR reports inherited Rust
checks separately; they cannot establish removal of APIs that remain present.
