<!--
Published verbatim as the mssql-python-rs PyPI project description (see
`readme` in pyproject.toml); it is republished on the next release. Keep the
content user-facing and every link absolute: repo-relative links do not
resolve on PyPI.
-->

# mssql-python-rs

Native runtime for the
[`mssql-python`](https://github.com/microsoft/mssql-python) SQL Server and
Azure SQL driver. Install and use `mssql-python` for the Python database API;
this package supplies its native components:

- **`mssql_py_core`** — a PyO3 extension that implements the SQL Server TDS
  protocol in Rust. It backs high-throughput paths (such as bulk copy) for the
  [`mssql-python`](https://github.com/microsoft/mssql-python) driver.
- **`mssqlodbc`** (alpha) — an ODBC driver for SQL Server, implemented in
  Rust. It exposes the native ODBC C API. It is under active development and
  validation for use as an opt-in backend for the `mssql-python` driver. It is
  not yet a complete general-purpose replacement for Microsoft ODBC Driver 18
  for SQL Server.

## Platforms

Prebuilt wheels for CPython 3.11+:

- **Windows** — x64 and ARM64
- **macOS 15+** — universal2 (x86_64 + arm64)
- **Linux** — glibc (`manylinux_2_28`, `manylinux_2_34`) and musl
  (`musllinux_1_2`), on x86_64 and aarch64

The Linux wheels require system OpenSSL: 1.1 for `manylinux_2_28`, or 3 for
`manylinux_2_34` and `musllinux_1_2` (`libssl3` on Alpine). Windows and macOS
do not require OpenSSL.

## Documentation

For SDK authors integrating the native runtime:

- `_ASYNC_JSON_SNAPSHOT_VERSION = 1` identifies the private `_JsonSnapshot(text)`
  bridge for async scalar `execute` and eager `executemany` inputs. It owns strict
  UTF-8 text and binds native JSON without parsing or serializing it again.
  Empty text retains non-NULL JSON framing; JSON validity is checked by the server.
  Only an absent hint or native `SQL_JSON` (`244`) with omitted/zero size and
  scale is accepted. Existing hinted dict/list conversion is unchanged; bare
  `None` retains its existing SQL NULL inference. Results remain text.
  This does not enable public Python APIs, TVPs, output parameters or bulk copy,
  or establish compatibility with older installed runtimes.
- `_ASYNC_STREAMING_TVP_VERSION = 1` identifies the private
  `_StreamingTableValuedParameter(type_name, columns, rows)` adapter for async
  `execute`, including prepared execution and mixed scalar parameters. Columns
  use native input-hint triples. Construction validates declarations without
  iterating rows. After exclusive connection admission, synchronous producers run
  on the initiating event-loop thread with its Python context; keep them
  short-running. The driver requests one row at a time rather than reading ahead.
  Each row costs a cross-thread round trip to the event loop, not a network round
  trip. For large inputs with inexpensive rows, scheduling can cost more than
  converting the cells. Driver-owned source and iterator references are also released on
  that loop, even if execution fails before the first pull, so interrupted
  generators can finalize there. Closing the connection cancels a pending row
  wait without starting a queued producer callback; it does not interrupt Python
  code already running. Keep the loop running through
  cancellation settlement. Only one converted row is retained across network waits,
  without holding the GIL. JSON cells require `_JsonSnapshot` or SQL NULL (`None`).
  This adapter's JSON columns use NVARCHAR(MAX) metadata and UTF-16LE cells on the wire,
  retaining the declared server table type's JSON validation. Scalar JSON
  remains native UTF-8; synchronous TVPs, eager native TVPs, and bulk copy are
  unchanged. This mapping is selected
  before sending, not a fallback or retry.
  Sources are not replayed, and the same adapter cannot be bound twice.
  `executemany` rejects this adapter; the existing eager `TableValuedParameter`
  is unchanged. Producer exceptions are preserved after withdrawing the request
  or retiring an unrecoverable connection. Successful withdrawal after a producer
  error preserves pool reuse; failed recovery still discards the connection.
  Driver cancellation maps to
  `OperationalError`, including while waiting for a row producer. Cancellation
  uses the settlement hook described below; partial transmission does not promise
  transaction rollback.
- `_ASYNC_JSON_RESULT_VERSION = 1` identifies readonly async cursor
  `native_column_type_ids`: a tuple of TDS type IDs aligned with `description`,
  or `None` without result metadata. Native JSON is `244`, not inferred from a
  Python `str` type. Execute, nextset, buffered results, and state clearing
  publish both snapshots together. Native fetches still return JSON text;
  SDKs own execution-scoped object decoding and converter policy.
- Synchronous and asynchronous native cursor fetches share strict UTF-8
  decoding for strings and native JSON. Malformed UTF-8 raises
  `mssql_py_core.DataError` identifying the
  zero-based column ordinal rather than returning replacement characters.
  UTF-16 and legacy code-page replacement decoding are unchanged. This policy
  applies to `mssql_py_core`, not the ODBC backend.
- Async cursors retain their logical connection when the connection wrapper is
  collected. Explicit `await connection.close()` revokes cursor access;
  `await cursor.close()` leaves the parent and sibling cursors usable. The last
  logical owner discards any remaining direct client. After parent revocation,
  cursor close releases local results even if an earlier close attempt was
  interrupted by connection shutdown.
- Native async execute, executemany, and streaming fetch/nextset awaitables
  expose an internal `_cancel_and_settle()` hook for SDK integration. Buffered
  and exhausted fetch/nextset paths and `fetchmany(size <= 0)` do not expose
  the hook; SDKs must check for it before invoking it. The hook signals
  only the originating operation and returns an awaitable that completes after
  protocol recovery. Shield that awaitable from caller cancellation before
  reusing the connection. Recovery is bounded to five seconds from the first
  cancellation; repeated waits do not restart that budget. Failed or timed-out
  recovery leaves the connection broken. Worker interruption, delivery-task
  join failures, and cancellation timeouts raise `OperationalError`.
  Cancelling the original Python future alone still returns immediately while
  recovery runs in the background. The hook adds per-operation lifetime
  bookkeeping, not per-row copies, and does not change synchronous or
  connection/authentication APIs.
  Streaming `fetchone()` repeats this bookkeeping for each row. Relative to
  the `pyo3-async-runtimes` delivery bridge, successful delivery adds one
  blocking task/GIL acquisition to release backup Python references after
  delivery. This preserves their lifetime through worker failure and recovery,
  but cleanup can contend with subsequent fetches. `fetchmany()` and
  `fetchall()` amortize the per-call cost. A
  [fetch-loop benchmark](https://github.com/microsoft/mssql-rs/blob/main/mssql-py-core/benchmarks/fetchone_delivery.py)
  uses the existing test connection settings to measure warmed native
  `fetchone()` and `fetchmany()` loops, excluding connection and execute time.
  Streaming fetches retain exclusive session ownership during Python row
  conversion while rows or later result sets remain. Cancellation can settle
  that batch even after conversion succeeds: if cancellation wins before
  fetch completion is accepted, converted rows are discarded rather than returned.
  Recovery does not wait for conversion. Fully exhausted batches release
  ownership before conversion, so blocked conversion does not delay reuse.
  Native completion does not end cancellation recovery: while an undelivered
  result retains a batch, its worker and operation generation remain active
  until the Python event loop accepts the result or cancellation settles it.
  A settlement hook cannot cancel later work after result delivery wins.
  If the original Future remains pending, cancellation of a queued successful
  result is reported only after recovery finishes; failed recovery reports
  its original error instead of a generic cancellation error.
  After cleanup and cursor-state publication release ownership, logging does
  not delay settlement. Timeout retirement checks the originating operation
  and fetch generation atomically, so stale waits cannot break newer work.
  Settled workers may outlive their event loop without retiring a connection
  reused on another loop. Late results are not scheduled for already-cancelled
  Futures.
  Credential-provider cancellation during idle session recovery propagates
  `CancelledError` without permanently breaking the logical connection when no
  batch is open; a later query can retry recovery.
  Provider failures and exhausted reconnect attempts before request admission
  likewise preserve retryability. Failed recovery that leaves the transport dead
  after request admission or a previous-batch drain retires the session before
  signalling settlement, including buffered `executemany()` reads.
- Concurrent async connection closes await one teardown outcome. Cancelling a
  close waiter does not stop cleanup. Direct close uses one five-second budget
  to settle operations, drain results, finalize transactions and close the
  transport. Explicit close rolls back active transactions even in autocommit
  mode; clean context exit commits only when autocommit is off. Cleanup failures
  are reported, without masking an existing block exception. A broken connection
  is discarded, and a clean exit requiring commit reports failure. Cursor
  finalization racing close preserves the same transaction intent.
  Cleanup rechecks its original deadline after waiting for transaction
  authorization; an expired budget cannot start transaction finalization.
- Cancelling `executemany` during parameter binding leaves the connection and
  existing transaction usable. After execution claims the session, await its
  cancellation settlement hook before reusing the connection. Query workers
  remain registered with the connection so concurrent close can join them within
  its cleanup budget. Close rechecks interruption after draining and publishes
  its outcome atomically with cancellation. Cancellation before commit authorization prevents
  the request; cancellation afterward reports failure with a potentially unknown
  transaction outcome, without retrying commit.
- A broken connection still needs `await connection.close()`. The `closed`
  property indicates teardown, not whether the connection is healthy.
  Cursor close reports a broken-session interruption as `InterfaceError`,
  including when the session breaks while that close waits for client access.
- Explicit `commit()` and `rollback()` also recheck interruption after draining
  and before reporting completion. Interruption before authorization prevents
  finalization; interruption during finalization reports an unknown outcome
  without retrying the transaction request.
- If creating a `commit()` or `rollback()` awaitable fails before native work
  starts, pending transactions and unread cursor results remain available.
- Internal async pooling uses a loop-bound native `_AsyncPool` adapter with
  explicit acquisition, cleanup and shutdown budgets. It supports SQL password
  plus system- or user-assigned managed identity and client-secret service
  principal authentication with a trusted tenant (`entra_tenant`);
  `managed_identity_tenant` remains a compatibility alias for managed identity.
  System-assigned identity also requires its trusted current ARM `principalId`
  (`managed_identity_principal_id`) so an identity replacement cannot reuse the
  previous principal's session. The service-principal key and binding include a
  process-keyed secret fingerprint, so credential rotation opens a different
  physical session. `ActiveDirectoryDefault` is pooled with a trusted
  `entra_tenant` and keyed by the exact token its driver-owned
  `DefaultAzureCredential` resolves once per connect, because Default can
  resolve to a different identity over time; the credential is closed after
  each token attempt settles. Provider failures raise `OperationalError` with a
  sanitized cause; SDK exception messages, tracebacks and notes are not exposed.
  Cancellation and driver-generated tenant diagnostics remain distinct.
  It does not enable a public pooling API or change
  the sync pool. Certificate credentials, trusted and other Entra pooling, MARS
  and Always Encrypted remain unsupported. Borrowed SQL password connections
  recover transparently under `connect_retry_count` and `connect_retry_interval`
  (the direct defaults when omitted; zero disables recovery); pooled Entra
  connections, including `ActiveDirectoryDefault`, are not recovered. See the
  [pool contract](https://github.com/microsoft/mssql-rs/blob/main/mssql-py-core/src/pool/README.md#authentication-rollout-boundary)
  for the current authentication boundary and lifecycle.
- [Connection settings](https://github.com/microsoft/mssql-rs/blob/main/mssql-tds/docs/connection-behavior.md#connection-policy-and-migration)
  for native connection options and defaults.
- [Bulk-copy behavior](https://github.com/microsoft/mssql-rs/blob/main/mssql-py-core/docs/bulk-copy.md)
  for the internal JSON snapshot bridge, Arrow text/schema boundaries,
  fail-fast source handling, decimal rounding, and datetime string precision,
  offsets, and validation.

For contributors, the
[async pool context guide](https://github.com/microsoft/mssql-rs/blob/main/mssql-py-core/src/pool/README.md)
maps internal types and ownership.

## Vector bulk-copy bridge

`BulkCopyVector(values, base_type="float32")` is the typed bridge used by host
drivers to preserve vector dimensions and SQL base type through row bulk copy.
Both base types hold float32 application values; the TDS core encodes FLOAT16.
Dimensions must match the destination column.

Like Microsoft.Data.SqlClient's SqlBulkCopy, the client never converts between
FLOAT32 and FLOAT16. Each vector column is declared in INSERT BULK and
COLMETADATA with its source base type, and SQL Server converts it to the
destination (round-to-nearest; values outside the FLOAT16 range fail on the
server). For row sources, each vector column's representation is fixed by its
first non-NULL cell, looking ahead up to 1000 rows. A `BulkCopyVector` declares
its own base type. JSON text in a FLOAT16 column is declared as
`varchar(max) COLLATE Latin1_General_100_BIN2_UTF8` for SQL Server to parse. A
list, JSON text in a FLOAT32 column, or no non-NULL cell in those rows keeps the
destination base type. Later cells use that declaration: a `BulkCopyVector` must
have the declared base type, lists are encoded with the declared base type, JSON
text is parsed only for a FLOAT32 declaration, and a column declared as JSON
text accepts only JSON text. So a list followed by a `BulkCopyVector` of the
other base type is rejected, while lists after a cross-base `BulkCopyVector` are
sent with that vector's base type. Host drivers can declare a representation
directly with `BulkCopy::set_vector_bulk_input` in mssql-tds.

Arrow bulk copy accepts `fixed_size_list<float32>` for both SQL vector base
types. The list size must match destination dimensions. Field metadata
`mssql.vector.base_type` (`float32` or `float16`) declares the source base type,
converted by SQL Server as above; untagged fields are converted to the
destination base type, like list cells. Parent NULLs are supported;
NULL elements, non-finite elements and, for FLOAT16 sources, magnitudes
above 65504 are rejected during serialization. Sliced lists and
chunked inputs retain normal Arrow offsets. No Python row materialization or
JSON/binary fallback is used for Arrow vectors.

## License

Licensed under the [MIT License](https://github.com/microsoft/mssql-rs/blob/main/LICENSE).
