# Phase 7: partial Rust borrowed-cell adaptation

Refs #1032. Content stack: #1033 -> #1034 -> #1035 -> #1036 (documentation only)
-> #1037 (documentation only) -> this phase. Overall status: **PARTIAL / YELLOW**
for the implemented Rust delta, **RED** for the full phase dependency gate.

## Implemented scope

`TokenRow` and the Rust `ArrowBulkRow` now borrow eligible existing cell storage
into the same checked `StreamingBulkLoadWriter` and phase 3/4 PLP sources.
No raw access, background producer, second serializer or row-wide converted
snapshot is introduced. Each cell completes before the next is converted.

| Input and destination | Adaptation |
| --- | --- |
| Binary / LargeBinary / FixedSizeBinary or TokenRow binary -> unencrypted VARBINARY(MAX) | Borrowed bytes, `BinaryPlpSource`, known wire-byte length |
| Utf8 / LargeUtf8 or TokenRow string -> unencrypted VARCHAR(MAX) / NVARCHAR(MAX) | Borrowed UTF-8, `TextPlpSource`, incremental destination encoding |
| TokenRow XML -> unencrypted XML with NVARCHAR(MAX) bulk metadata | Borrowed UTF-8, `XmlPlpSource`, existing one-leading-BOM policy |
| NULL, non-MAX, encrypted, specialized or other cells | Existing ready conversion and validation |

Materialized binary, text and typed XML with at most 64 KiB of input stay on the
ready path (binary bytes or UTF-8 input bytes for text/XML). This avoids one
64 KiB streaming staging allocation for binary and two for text/XML. Ready
conversion still copies/allocates proportional to the cell. Larger eligible
cells stream as above. The inclusive cutoff matches one staging buffer, not a
measured optimal crossover, and does not change explicit PLP sources. Short
binary uses the existing ready serializer's unknown-length PLP header rather
than the borrowed stream's known-length header; payload and NULL semantics are
unchanged.

Eligibility checks logical SQL type, matching wire type, PLP metadata and both
encryption indicators. JSON and UDT are not ordinary MAX merely because their
wire type looks similar. String-to-XML stays on its existing ready path: it
must not gain the BOM behavior of a typed XML value. TokenRow decimal reduction
remains exact; Arrow reduction remains round-half-away-from-zero. Integer
widening, temporal scale normalization, ordinal mapping rules and failure
behavior continue through the existing adapter normalization. The public
`arrow_value_to_column_value` still returns owned ready values unchanged.

## Memory and demand accounting

Borrowing removes the eligible cell's adapter-owned full-size clone/conversion;
it does **not** eliminate the original input allocation. A row view retains the
entire `Arc<RecordBatch>` and all backing allocations. A sliced Arrow array or
small borrowed view may keep a much larger allocation alive. `TokenRow` retains
its complete input row, and caller-owned collections/iterators may retain more.
The existing lazy batch iterator does not request the next batch during a
blocked write. Tests gate packet sends and observe batch demand and backing
ownership; the capture sink itself retains all output and is not a benchmark.

The common PLP writer has its documented per-cell buffers (binary: 64 KiB;
text/XML: 64 KiB input plus 64 KiB output and codec scratch). Packet buffers,
metadata and accumulated INFO/diagnostic messages are additional driver memory.
There is no measured allocation, peak-RSS, throughput or zero-copy guarantee.
Ready fallback can still allocate proportional to the current cell. No live
SQL Server/Azure SQL or quantitative memory/performance acceptance is claimed.

## Retained-input compatibility migration

`BulkLoadRequest::send(row)` still retains rows until `finalize()`. Dropping it
before finalization still performs no I/O and leaves the connection usable.
The borrowed-cell adaptation only changes serialization after finalization;
it does not make this compatibility request bounded or eagerly transmitting.

For new synchronous row sources, prefer `BulkInsert::send(lazy_iterator)` or
`send_arrow_batches(lazy_batches)` without first collecting the source. Supply
rows in destination order under the existing mapping contract; do not rely on
source reordering/skipping. This retains each row/batch while writing it and
can begin I/O before iteration finishes, unlike the buffered compatibility API.
Treat that timing difference as an application migration decision, not a
transparent replacement for code depending on drop-before-finalize behavior.
For large externally produced cells, the additive low-level `BulkLoadRowMut`
and typed PLP sources are available, but the proposed high-level async driver
and cancellation integration are **not published in this stack**.

## Raw-writing compatibility migration

`packet_writer()` and `write_raw_bytes()` remain available, unvalidated legacy
escape hatches. Their presence means checked ordinal/framing invariants are
not universal. New adapters should write ready cells with `write_column_value`
and eligible streams with the typed binary/text/XML methods, awaiting each in
order. Do not write ROW, PLP headers/chunks/terminators or DONE manually.

No `#[deprecated]` attribute, warning, removal or behavior change is added to
the retained-input or raw APIs here. An approved notice release, replacement
API readiness, compatibility fixtures and a migration window must precede the
breaking-release removal/restriction decision. This avoids unexpectedly
breaking users compiling with `-D warnings`.

## Explicitly incomplete work

Phase 5 #1036 publishes only its fallback documentation; the async/cancellation
runtime exists as artifacts, not repository code. Phase 6 #1037 is a decision
record, not the complete atomic Python per-cell migration. `convert_row` and
`PythonBulkRow::Converted` are unchanged. Python Arrow integration is therefore
not partially migrated alongside that old row converter. Complete phase 5
publication and phase 6's vector representation, mutation/failure-timing and
release decisions remain prerequisites for full phase 7 acceptance. Rust
borrowed adaptation is independently reviewable; it does not satisfy those
missing dependencies or authorize a release.
