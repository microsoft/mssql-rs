# Phase 8: async Python whole-row facade - decision needed

Status: **RED / blocked, documentation only**. Refs microsoft/mssql-rs#1032.
No async bulk method or operation facade is implemented by this phase.
Existing `PyAsyncCursor.execute` and `executemany` behavior is unchanged.

## Content stack and dependencies

The fork branch `bulk/phase8-async-python` follows `bulk/phase7-arrow-tokenrow`.
Order: foundation #1033 -> binary #1034 -> text/XML #1035 -> async/cancel #1036
-> atomic Python #1037 -> Arrow/TokenRow phase 7 -> this phase.
All upstream drafts target `main`; the immediate predecessor is a content
ancestor in the fork, not an upstream PR base branch.

Two required runtime dependencies are unavailable on the published stack:

- Phase 5 is a publication-decision document, not the tested async/cancellation
  engine. See [the exact-byte publication blocker](bulk-phase5-publication-decision.md).
- Phase 6 has not implemented the single per-cell adapter for live and
  vector-bearing Python rows. Both `convert_row` and row-wide
  `PythonBulkRow::Converted` snapshots still remain. See
  [the atomic migration gates](bulk-phase6-python-migration-decision.md).

An async wrapper around the old converter would preserve the duplicate
conversion paths that the proposal rejects. A separate executor or serializer
would violate the common-engine requirement. Neither is an acceptable fallback.

## API decision requested

Approve or defer an additive `PyAsyncCursor` bulk API accepting an async
iterator of whole-row tuples and using exactly the phase-6 adapter with the
phase-5 driver. Decide its name, options/result shape, task-cancellation mapping,
source finalization ownership, and connection busy/reentrancy rules before
stabilization. The recommendation is one awaited whole-operation method first;
a separate `send(row)` operation object is optional and would also need explicit
finish/abort lifetime semantics. This draft approves neither signature.

Do not repurpose `executemany`: its documented contract validates the complete
parameter iterable and buffers row-producing results. It is not a streaming
bulk-input implementation and must retain its existing behavior.

## Completion gates after dependencies land

| Area | Required evidence |
| --- | --- |
| Shared conversion | Same per-cell adapter for sync/async tuple APIs, including vectors; no second converter or wire path. |
| Pull ownership | Await one row/cell/chunk at a time, retain only active owned Python references, no unbounded queue or background collection. |
| Python boundaries | No GIL-held borrow across network awaits; immutable ownership and bounded mutable copies; same approved mutation contract as phase 6. |
| Cancellation | Pending async iterator, cell reader, network write, and response cancellation; preserve original exception identity/traceback and safe connection disposition. |
| Lifetime | Cancellation and abandoned tasks cannot falsely finalize DONE or reuse an unsettled connection; source close/abort behavior is explicit. |
| Batching | Empty input, batch sizes 0/1/N, partial final batches, source errors, and prior committed batches remain distinguishable from serialized counts. |
| Verification | Python-crate-local build/lint and focused Python async tests, plus memory/backpressure fixtures and server tests for claimed support. Root Rust checks alone are insufficient. |

## Evidence and limitations

Source inspection confirms `mssql-py-core/src/async_cursor.rs` delegates
`execute` and `executemany` to `async_execute`, while the existing synchronous
bulk adapter still performs whole-row conversion. This decision document adds
no runtime behavior. No async Python bulk test, concurrency, memory, or
performance result is claimed. The PR records inherited Rust checks separately;
those checks cannot validate this absent facade.
