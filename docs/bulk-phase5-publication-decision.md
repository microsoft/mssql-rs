# Bulk phase 5: RED - publication decision required

Refs #1032. Depends on #1035. Stack: #1033 -> #1034 -> #1035 -> phase 5.

## Status

**This branch does not ship the phase-5 runtime implementation.** It contains this decision record only, above phase 4 (`de8585e54313cf785fa10458783a18d9cb0f92d3`). The complete implementation was developed and validated in an isolated workspace and preserved as immutable artifacts. This is a RED decision-needed draft, not a completed feature or merge-ready change.

## Publication blocker and decision

The restricted broker exposes only full inline-content file updates. It has no reviewed workspace, artifact, patch, or chunked publication bridge. Its nominal limits are 1,000,000 JavaScript code units per file and a 2,000,000-byte HTTP body; no broker size rejection is claimed here.

The validated implementation spans 15 files and 799,791 bytes. The required seven-line production read-deadline fix is inside `mssql-tds/src/connection/transport/network_transport.rs`, whose complete replacement is 358,101 bytes / 9,008 lines. That whole-file argument cannot be safely emitted within this agent's single-response output budget. Multiple partial updates would overwrite, not assemble, the file. The fix was not omitted, and no alternate endpoint, runner credential, deployment, or identity workaround was used.

**Decision required:** provide a separately reviewed and explicitly approved broker snapshot publisher that transfers validated workspace/artifact bytes without model transcription, or another authorized exact-byte publication mechanism. This draft grants no approval to deploy that capability. Until exact publication and blob verification succeed, downstream phases must treat the phase-5 runtime dependency as unavailable.

## Preserved implementation

The source uses one checked writer, batching, serialization, and recovery pipeline for ready iterators, fallible streams, and mutable reader-owning rows. It adds high-level `try_send`, `send_stream`, `send_stream_mut`, and cancellation builders without required public options fields or legacy row-trait methods. It carries one absolute deadline through setup, metadata, row/cell/chunk production, transaction requests, packet writes, and production network reads. Packet settlement remains distinct from bounded request recovery; original errors, transaction INFO, conversion-loss diagnostics, and dropped high-level future retirement are retained.

Private session artifacts (not public GitHub downloads):

- Complete validated file payload plus per-file Git blob and SHA-256 manifest: `artifact://7e553abb-30c6-4289-848c-5129c6ae0430/phase5-publication-envelope.json`. Artifact SHA-256: `670377fb624f53aa22f856323b606f2c07f0de9a13760651a7737ab72a0e25fe`.
- Complete patch: `artifact://7e553abb-30c6-4289-848c-5129c6ae0430/phase5-patch-envelope.json`. Artifact SHA-256: `e4d2c6a091e93025f950518fdb03cbb7d25b696b673b8e24de237bdcfdf19bc0`.

Each artifact is an unchanged broker JSON response with a `content` field. Decode that field once for the patch; decode its JSON value once more for the publication payload. The decoded patch is 88,934 bytes, SHA-256 `42578ce220e2e8e7b7ab8498aa3e0f641f4743f4e448141bc37ede87b59c4c1b`. Reverse-application checks against the validated workspace passed. Workspace: `ws-9cf55de251dc6d6fed76b9ac`; preserve it until publication is verified.

## Validation of preserved code, not this branch's runtime

| Command | Result |
| --- | --- |
| `cargo bfmt` | Exit 0 |
| `cargo bclippy` (workspace, frozen, all features and targets, warnings denied) | Exit 0 |
| `cargo nextest run -p mssql-tds -p mssql-rs --lib --frozen --no-fail-fast -E 'test(bulk) \| test(operation::) \| test(core::tests::) \| test(io::packet_writer) \| test(connection::transport::network_transport)'` | Exit 0; 419 passed, 0 failed, 2,631 skipped |
| `cargo test -p mssql-rs --test data_api_compile --frozen` | Exit 0; 1 harness test, 16 compile fixtures passed |
| `TMPDIR="$PWD/target/phase5-doctest-tmp" cargo test -p mssql-rs --doc --frozen` | Exit 0; 14 passed, including generated async reader example |
| `TMPDIR="$PWD/target/phase5-doctest-tmp" cargo test -p mssql-tds --doc --frozen bulk` | Exit 0; 5 passed, 21 ignored, 29 filtered |
| `git diff --check`; `git apply --check --reverse phase5.patch` | Both exit 0 |

Coverage includes pending streams/cells/chunks, non-Unpin sources, borrowed mutable readers, empty versus source-error EOF, batch sizes 0/1/N and partial batches, committed-batch preservation, source-error precedence, packet settlement, setup interruption, dropped futures, and transaction diagnostics. Loopback mock-server metadata cancellation/deadline tests both recovered via ATTENTION and reused the connection; each completed in approximately 114 ms for a 100 ms remaining deadline/cancellation trigger.

## Honest limits

No full `cargo btest`, live SQL Server matrix, Windows validation, performance/RSS/allocation benchmark, or real external CEK-provider integration was run. The existing mock server does not implement the full bulk payload, so packet/transaction/bulk cases use the existing scripted transports and packet sinks where appropriate. Retained diagnostics can grow independently of the bounded data path. Synchronous callbacks are not preemptible; serialized-row counts are not durable commit counts.

Initial all-crate doctests failed: the default temporary directory was non-executable, and the unmerged native run exposed unrelated private-module examples. An executable workspace TMPDIR fixed the root and targeted bulk doctests; the full native doctest suite is not claimed green.
