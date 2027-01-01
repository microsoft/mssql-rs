---
applyTo: "mssql-odbc/**"
---

# mssql-odbc Engineering Instructions

Crate-specific requirements for changes under `mssql-odbc/`.

## Index

- [1. Before making changes](#1-before-making-changes)
- [2. Parity reference: the classic C++ msodbcsql driver](#2-parity-reference-the-classic-c-msodbcsql-driver)
- [2.1. Verifying parity claims and recording deviations](#21-verifying-parity-claims-and-recording-deviations)
- [2.2. ODBC version handling](#22-odbc-version-handling)
- [3. No panics](#3-no-panics)
- [4. Diagnostics and error handling](#4-diagnostics-and-error-handling)
- [5. Unsafe code](#5-unsafe-code)
- [6. Ownership and memory](#6-ownership-and-memory)
- [6.1. Application lifetime contracts and bug scope](#61-application-lifetime-contracts-and-bug-scope)
- [7. Concurrency](#7-concurrency)
- [7.1. Handle hierarchy and locking](#71-handle-hierarchy-and-locking)
- [7.1.1. DM guarantees we rely on](#711-dm-guarantees-we-rely-on)
- [7.1.2. Locking rules](#712-locking-rules-mirroring-msodbcsql)
- [7.2. Descriptor writes during a fetch or execute](#72-descriptor-writes-during-a-fetch-or-execute)
- [7.3. Prepared parameter definitions](#73-prepared-parameter-definitions)
- [8. FFI boundary conventions](#8-ffi-boundary-conventions)
- [9. Types and casts](#9-types-and-casts)
- [10. Testing](#10-testing)
- [11. Performance and FFI data movement](#11-performance-and-ffi-data-movement)

## 1. Before making changes

- Read [mssql-odbc/README.md](../../mssql-odbc/README.md) for project status,
  architecture, and build/test instructions.
- Follow the repository-wide conventions in
  [copilot-instructions.md](../copilot-instructions.md).

## 2. Parity reference: the classic C++ msodbcsql driver

The classic C++ Microsoft ODBC Driver for SQL Server is the authoritative
implementation reference for compatibility work. Its source is in the
`SqlClientDrivers` Azure DevOps organization, `msodbcsql` project and repository,
on the `master` branch.

### 2.1. Verifying parity claims and recording deviations

- Read the owning msodbcsql caller and implementation before matching,
  rejecting, or documenting behavior. Do not infer behavior from MS Learn or
  another SQL Server driver.
- A source reading does not establish retail behavior. Support every behavioral
  parity claim with both a source citation (file, function, and relevant branch)
  and a measurement that records `SQL_DRIVER_VER` and the tested build. Where
  the Driver Manager prevents the claim from being measured through a normal
  application path, a source citation alone is admissible if the entry states
  its evidence level and names the measurement that would close it.
- Measure every arm of the claim, not only the single-threaded case of a
  populated result. A state selector's expected SQLSTATE is a parity claim for
  each state it distinguishes, and an existing unit test's expectation is no
  evidence on its own. Cross the result's shape (with columns, without columns,
  an error result) with how the statement got there (fresh, prepared, executed,
  closed or cancelled). Treat a call made while another thread is inside the
  statement as its own arm. Driver Managers serialize same-handle calls (the
  Windows DM, and unixODBC at `Threading` 1-3), so measure that arm with the
  driver DLL loaded directly. A unit test that sets a state flag proves this
  driver's branch, not the reference's behavior. Likewise, an e2e expectation
  for what a Driver Manager answers itself needs a run under that DM, not a
  source reading: default unixODBC builds leave NR_PROBE off, so every
  successfully executed statement is in S5 and its metadata calls reach the
  driver.
- CI compares against the version pinned by `msodbcsqlVersion` in
  `.pipeline/validation-pipeline.yml`. Use the e2e runner's
  `--compare-with-msodbcsql` mode for observable parity checks.
- `SKIP_IF_COMPARING_MSODBCSQL()` removes the assertion from the
  reference-driver leg, so add or retain it only for one of three reasons:
  a case asserting mssql-odbc-specific behavior the reference does not share at
  all (a "not implemented" response, for example); a measured divergence; or a
  documented gap tracked by a work item where asserting the reference leg would
  need a server capability the suite cannot assume. Anything else should assert
  on both legs. When the test exists solely to pin one divergence that already
  has a registry entry, prefer asserting each leg's expected result over
  skipping, so the reference stays measured on every run; see the carve-out in
  [the e2e README](../../mssql-odbc/tests/e2e/README.md).
- A consumer-based divergence requires evidence from both the consumer's
  routing path and its delivery path.
- Parity covers which call reports a diagnostic, not only its SQLSTATE. Ask
  which API call reads the tokens that produce it (the fetch that reads past a
  row set's DONE, the execute that finds an empty row set, the
  `SQLMoreResults` that reaches an empty final row set, or the terminal
  `SQLMoreResults`). Measure each call shape that can do so: bound and unbound
  columns, single-row and block fetches, empty and non-empty first and final
  row sets, and a rowset above one row (`SQL_ATTR_ROW_ARRAY_SIZE` or
  `SQL_ROWSET_SIZE`) set before or after execute, and before `SQLPrepare` for
  a prepared statement. Include the batch's earlier results (a row count
  before or between row sets, and a message-only result such as PRINT or
  low-severity RAISERROR, at execute and when `SQLMoreResults` lands on it)
  and the tokens between a row set's DONE and the
  return tokens: a counted `DONEINPROC` (an assignment under
  `SET NOCOUNT OFF` at the procedure's end) versus a count-less one, so
  measure `NOCOUNT ON` and `OFF` at the procedure's end. Classify such a
  `DONEINPROC` by its count flag, not by its command tag.
  Cross the axes: measure every row-set shape under each
  cursor setting, since a shape can change which call reports only under one
  setting. Every branch that opens a batch (row set first, count or message
  first) must set the same reporting state; pin each branch under each cause
  that defers reporting (a block cursor on a count-first batch, not only on a
  row-set-first one). When a measured rule is reverted, invert its assertions
  instead of deleting them, so a reintroduction fails. Pin each driver's reporting call in e2e. A test
  that accepts the diagnostic from whichever call happens to post it cannot
  fail when delivery moves. At an exact fetch budget, can read-ahead publish
  an unbound rowset's outputs too soon? Fill the budget, assert the outputs
  are untouched, then assert delivery on the next fetch.
- Take any application setting an execute depends on (rowset size, bindings,
  attributes) while staging that execute under its `EXEC_STARTED` claim, and
  store it with the execute. Ask: can another thread change the setting
  between staging and the code that reads it? Reading it after the wire I/O
  lets a concurrent setter change the result of an execute already in
  flight. Pin it with a test hook that runs the setter on another thread
  after staging and asserts the staged value wins.
- Every describe call (`SQLNumResultCols`, `SQLColAttribute`, `SQLDescribeCol`,
  the IRD) must read one description source. When a fix changes what one of
  them answers in a statement state, assert the others in that same state,
  including the IRD's `SQL_DESC_COUNT` through `SQLGetStmtAttr`
  (`SQL_ATTR_IMP_ROW_DESC`) and `SQLGetDescField` on both legs. Cover the
  failure arm of every call that can end a batch (an execute, fetch or
  `SQLMoreResults` that fails while reading the return tokens), not only its
  success arm, and check the describe calls again after the terminal
  `SQLMoreResults`.
- Record every deliberate deviation that meets the registry's
  [entry criteria](../../mssql-odbc/docs/parity-deviations.md#updating-this-document)
  in that file as part of the same change. The registry entry must state what
  msodbcsql does, what this driver does instead, why the difference is
  intentional, and any required sign-off. Link a work item when one tracks
  follow-up work. Update the entry whenever the decision changes.
- Do not register an unimplemented behavior as a deliberate deviation. Track
  it as an implementation gap instead. The registry explains the exact
  boundary between these categories.
- A conversion or delivery helper is usually shared: bound fetch, the
  column-at-a-time cursor path, `SQLGetData` and procedure output parameters
  can all reach it. When a change alters what such a helper returns, list
  every API that reaches it before stating the change's scope. For each one,
  measure msodbcsql and pin the result in a test, or state that it is
  unchanged and why. Describe the application-visible result (values,
  SQLSTATEs, indicators) in [`docs/driver-guide.md`](../../mssql-odbc/docs/driver-guide.md)
  in the same change.
- When delivery of one value can span calls (a first read that truncates, then
  follow-up `SQLGetData` calls), a rule that holds for one call state is easily
  written as if it held for all, and a fallback path that keeps the older
  behavior is easily left out of a general claim. Audit question: does each
  rule in the guide name the call state it applies to (first call, follow-up
  after a warning, after an error) and the paths it does not cover (null target,
  a client encoding the fast path declines), and does it hold for every pairing
  of those paths with those call states? Required test shape: one test per
  documented call state and per excluded path, crossed with each other, that
  drives the exported call sequence and asserts the documented return code,
  indicator and bytes.

### 2.2. ODBC version handling

- **Supported contract: ODBC 3.x only.** The exported
  `SQLSetEnvAttr(SQL_ATTR_ODBC_VERSION)` implementation accepts
  `SQL_OV_ODBC3` and `SQL_OV_ODBC3_80`. It rejects `SQL_OV_ODBC2` and every
  other value with `SQL_ERROR` / `HY024` without changing the environment's
  previously selected version. **Preserve this behavior** and its
  `api::set_env_attr` unit tests.
- **Driver Manager behavior is not driver behavior.** A Driver Manager owns its
  own environment state and answers the application from it, so a test that
  invokes `SQLSetEnvAttr` through a Driver Manager measures the Driver Manager,
  not this driver's setter. Do **not** assume the Driver Manager maps a 2.x
  application onto the 3.x interface on the driver's behalf: unixODBC replays
  the application's declared version verbatim
  (`DriverManager/SQLConnect.c:1532-1538`), which is why the driver enforces
  the contract itself at `SQLAllocHandle(SQL_HANDLE_DBC)`. See
  [registry entry 14](../../mssql-odbc/docs/parity-deviations.md). **Do not add
  ODBC 2.x application behavior to the driver.**
- **Advertised driver version: ODBC 3.80.** The implemented
  `SQLGetInfo(SQL_DRIVER_ODBC_VER)` response is `"03.80"`.
  `SQL_ODBC_VER` describes the Driver Manager when one is present; the direct
  driver entry point also currently returns `"03.80"`. This represents the highest
  supported ODBC interface version for this driver.
- **Deprecated C identifiers remain valid in ODBC 3.x.** Normalize
  `SQL_C_DATE`, `SQL_C_TIME`, and `SQL_C_TIMESTAMP` to `SQL_C_TYPE_DATE`,
  `SQL_C_TYPE_TIME`, and `SQL_C_TYPE_TIMESTAMP` with
  `api::type_rules::canonical_c_type` before validation or conversion. **Do
  not reject an identifier merely because it originated in ODBC 2.x.**
  **Why:** ODBC 3.x headers still define these deprecated aliases, so a 3.x
  application may legally pass them without any Driver Manager translation.
- **C-type normalization does not apply to SQL type identifiers.** Values `9`
  and `10` are ambiguous in ODBC 3.x (`SQL_DATE`/`SQL_DATETIME` and
  `SQL_TIME`/`SQL_INTERVAL`). Parameter SQL types use the ODBC 3.x concise
  identifiers `SQL_TYPE_DATE`, `SQL_TYPE_TIME`, and `SQL_TYPE_TIMESTAMP` (`91`
  through `93`); ambiguous values are rejected with `HY004`. **Why:** folding
  an ambiguous SQL identifier would guess the caller's intent and could bind a
  different SQL type; the corresponding C identifiers have no such ambiguity.
- **Preserve the ODBC 3.0-to-3.8 behavior boundary.** Both versions are
  supported, but `SQL_C_DEFAULT` resolution uses `SQL_C_SS_TIME2` and
  `SQL_C_SS_TIMESTAMPOFFSET` only when the environment selected
  `SQL_OV_ODBC3_80`; `SQL_OV_ODBC3` uses the pre-3.8 defaults. **Keep this check
  centralized in `OdbcVersion::uses_3_80_types`.** **Why:** those extended C
  types entered the contract at ODBC 3.8; returning them to a 3.0 application
  would expose types and buffer layouts it did not declare support for.
- **Read the msodbcsql API entry point before interpreting downstream
  validators.** Its `SQLBindParameter` path maps `SQL_TYPE_DATE`,
  `SQL_TYPE_TIME`, and `SQL_TYPE_TIMESTAMP` to their older values, and maps
  `SQL_DOUBLE` to `SQL_FLOAT`, before validation. A downstream 2.x identifier
  therefore does not establish that an ODBC 2.x branch belongs in this driver.
  **Why:** reading only the validator loses the caller's normalization context
  and can make a transformed ODBC 3.x input look like native ODBC 2.x support.

## 3. No panics

- **Never** use `.unwrap()` or `.expect()` on `Result` or `Option` in
  non-test code. Tests under `#[cfg(test)]` may use them since panics
  there are caught by the test harness.
- Use `.unwrap_or()`, `.unwrap_or_else()`, `.unwrap_or_default()`, or
  pattern matching instead.
- For `Mutex::lock()`, return `SQL_ERROR` on poison — use `let Ok(state) = handle.inner.lock() else { return SQL_ERROR; }`. Do **not** recover via `e.into_inner()`.
  A helper that reads handle or descriptor state returns a `Result` rather
  than a default value (`false`, `0`, empty) on poison or a failed descriptor
  lookup, so its callers post `HY000` and fail. Test each caller with the
  lock poisoned.
- Never use `unreachable!()`, `todo!()`, or `unimplemented!()` in non-test code.
  Use explicit error returns instead.
- Array/slice access: prefer `.get()` over indexing (`[]`), which panics on
  out-of-bounds.

## 4. Diagnostics and error handling

- When a block operation softens per-item conversion errors, can it also soften
  an internal failure? Keep those outcomes separate. Cross a failed descriptor
  read and a conversion error with single-item, partial, empty and
  already-exhausted fetches; pin the return codes, diagnostics and buffer effects.
- For best-effort cleanup before another command, did the connection check admit
  the cleanup? Propagate pre-admission failures by phase, not by an error list.
  Reject a recovery login and assert one attempt, the original diagnostic, a
  retained handle and no command. Contrast an admitted cleanup RPC failure.
- All fallible internal functions should return `Result<T, E>` — never panic on
  failure.
- Map errors early: convert `Result` from external crates into the crate's own
  error types at the call site.
- At FFI boundaries, convert every `Result::Err` into the appropriate
  `SqlReturn` code (`SQL_ERROR`, `SQL_INVALID_HANDLE`, etc.).
- Store diagnostic info on the handle so `SQLGetDiagRec` / `SQLGetDiagField`
  can report it — don't discard error details. Three posters, choose by source:
  - `post_diag(state, DiagMsg)` — **preferred for driver-raised diagnostics
    that have a canonical SQLSTATE + message.** A `DiagMsg` bundles a fixed
    SQLSTATE with its message text into a single `ERR_*` constant in
    `sqlstate.rs` (e.g. `ERR_INVALID_CURSOR_STATE`, `ERR_FUNCTION_SEQUENCE`,
    `ERR_CONNECTION_DOES_NOT_EXIST`). This keeps a call site from pairing a
    message with the wrong SQLSTATE and defines a reused message exactly once,
    mirroring msodbcsql's `IDS_*` resource entries. In new code, prefer
    adding/using an `ERR_*` `DiagMsg` constant over inlining `post_sql_error`
    with a literal — especially when the same `(SQLSTATE, message)` pair
    appears, or could appear, in more than one place. Declare new constants
    inside the `diag_msgs!` block: it builds the prefixed text at compile time
    so `post_diag` stores a borrowed `&'static str` without allocating, which
    matters on hot paths such as the `01004` of a `SQLGetData` length probe.
  - `post_sql_error(state, sqlstate, native, message)` — the lower-level
    primitive for driver text built at runtime (`post_diag` bypasses it and
    posts the precomputed `DiagMsg` text). Use it directly only for genuinely one-off
    or **dynamic** messages (text computed at runtime) that don't warrant a
    constant. Posts exactly one record.
  - `post_tds_error(state, &tds_err, default_sqlstate)` — for any
    `mssql_tds::TdsError` bubbling up from the protocol layer. For
    `TdsError::SqlServerError` it fans out to one record per server-reported
    error, mapping each error number to a SQLSTATE via the static
    `SERVER_ERROR_TO_SQL_STATE_MAP` and falling back to the message's TDS
    severity class when the number is unmapped (`> 18` → `HY000`, `> 10` →
    `42000`, else `01000`, matching msodbcsql's `sqlcerr.cpp:1385-1401`); for
    other variants it posts a single record using `default_sqlstate`. Pick
    `08001` for connect-time failures and `HY000` for execution/fetch
    failures; a lost connection takes `08S01` unless the default is already
    `08xxx`. Do not add rows to `SERVER_ERROR_TO_SQL_STATE_MAP` to correct a
    single error's SQLSTATE — entries there are a permanent compatibility
    commitment, and the severity fallback already covers unmapped errors.
  Never hand-roll `post_sql_error` over a `TdsError` — you lose the
  per-server-error fan-out and the SQLSTATE mapping.
- `SQLGetDiagRec` and record-scoped `SQLGetDiagField` read diagnostics in
  msodbcsql order: row number, message-resource priority, then stable posting
  order. Sort only when a record is read; header fields do not trigger it.
  `DiagRecords` marks itself unsorted on any mutable access, so a run of
  record reads sorts once per change.
  Mapped SQL Server messages use priority 0; unmapped messages use the
  severity fallback priorities 40136, 40146, or 40401. Do not infer exact
  driver resource IDs from SQLSTATE; unmeasured driver diagnostics retain
  stable posting order. A parameter array's server messages take their row
  key from the 1-based parameter set the TDS client stamps on each ERROR and
  INFO as it arrives (`parameter_set`), so they sort set by set before
  priority. Their errors and messages are posted separately, so equal
  priorities fall back to arrival (`diagnostic_ordinal`), not posting order.
- Plain, unparameterized `SQLExecDirect` batches use statement-wise error
  continuation. An error result remains on the statement with the connection
  reserved, and `SQLMoreResults` continues to later statements. Prepared and
  parameterized execution paths retain their existing abort behavior. A
  statement error is returned before its DONE, and a row set's error inside a
  procedure is returned from its DONEINPROC, so call
  `TdsClient::complete_failed_statement` before keeping the connection: a
  failed last statement must release it, as msodbcsql does. Like msodbcsql's
  look-ahead, it reads the procedure's tail only as far as it arrives, one
  whole token at a time, within `PROCEDURE_TAIL_WAIT` (1 s, uncharged to the
  query timeout), and otherwise leaves the batch open, so a later statement
  still running neither holds the error back nor lets the timeout abandon the
  batch. The failed statement's result reports no affected-row count (`-1`),
  never the previous statement's, as msodbcsql's `OnMessage` resets it.
- A SQL Server error that ends a row set after a fetch delivered rows belongs
  to the next fetch, as in msodbcsql: the block fetch or read-ahead that finds
  it returns its rows and defers it in `pending_fetch_error`. While a
  continued batch remains, keep the connection reserved; once the batch is
  over, release it then (parity deviation 44). Either way the cursor stays
  open after a SQL Server error, so the next fetch reports the error, the one
  after returns `SQL_NO_DATA`, and `SQLMoreResults` reaches the next statement.
  Only a transport, protocol, or cancellation failure closes the cursor.
  `SQLMoreResults` reports an unread deferred error as the statement's error
  result (parity deviation 43). Treat only `SqlServerError` with an open batch
  as continuable (`is_continued_statement_error`); a usage error can coincide
  with another command's open batch.
- Every ODBC entry point must clear the handle's diagnostic records at API
  entry by calling `free_errors(...)` after acquiring the handle lock, so a
  fresh call starts without stale diagnostics.
  Cross-thread `SQLCancel` is an exception: it only signals the execution
  token and must neither clear nor post diagnostics belonging to the
  interrupted call. Cancelling a parked DAE sequence still clears its
  diagnostics before unwinding. An idle `SQLCancel` uses the shared
  `SQLFreeStmt(SQL_CLOSE)` cleanup and replaces stale diagnostics, appending
  `01S05` only if close succeeds. Keep its cancellation fence through the
  abandon; do not re-enter `begin_operation` while holding that fence
  (AB#49386). Once active-operation cancellation is ruled out, wait for brief
  statement-lock holders rather than skipping idle cleanup on contention.
  Snapshot exhaustion before resetting cursor state: an exhausted response
  must not claim the client again, because a DBC-scoped call may already own it.
  Every statement close — `SQLFreeStmt(SQL_CLOSE)`, `SQLCloseCursor`, idle
  `SQLCancel`, `SQL_DROP`, and the connection-scoped sweeps — abandons an owned
  pending response the way msodbcsql's `Cancel` → `ProcessTDSStream(TDS_TIMEOUT)`
  does (AB#49495): send ATTENTION and settle within the connection's
  cancellation budget, never let remaining server work run during a drain. Skip
  ATTENTION only when the response's final packet has already arrived. The
  abandoned tail's rows, messages, errors, and parameter-set completions are
  not reported; a diagnostic the cursor already read and deferred still is.
  Use row-aware cancellation so partially read rows and PLP values remain
  synchronized; test a delayed tail with a side effect.
  Discarding encrypted results must not resolve keys: a key-store provider can
  stall independently of the wire cancellation budget.
- **A success code is a promise about the caller's buffer, so never report
  `SQL_SUCCESS` for a call that wrote less than the indicator claims.** Report
  `SQL_SUCCESS_WITH_INFO` with `01004` when a read truncates, so the caller knows
  to grow its buffer.

## 5. Unsafe code

- Minimize `unsafe` blocks — keep them as small as possible and comment
  the safety invariant they rely on.
- All raw-pointer writes must be guarded by a null check first.
- For the ubiquitous "write to caller out-param if non-null" pattern, use
  `crate::api::util::write_if_some(ptr, value)` instead of hand-rolling
  `if !ptr.is_null() { unsafe { ptr.write(v) } }`. The helper is the single
  audited chokepoint for that pattern. Skip the helper only when an outer
  null check guards expensive work that should be elided on null
  (e.g., looking up a value before writing it).
- Treat every pointer received from C as potentially null, invalid, or
  misaligned. Validate it before dereferencing it or performing any operation
  that assumes validity, bounds, provenance, or alignment, such as `ptr.add`,
  `slice::from_raw_parts`, or creating a reference.
- **Never assume an application buffer is aligned.** ODBC does not require the
  application to align `ParameterValuePtr`, `TargetValuePtr`, or
  `StrLen_or_IndPtr` for the type being transferred — an app may point at an
  offset inside a packed struct or a byte array. Read and write them with
  `read_unaligned` / `write_unaligned` (or `copy_*` helpers) rather than `*ptr`,
  `ptr::read`, or a reference. This is not defensive: in Rust a misaligned plain
  read is undefined behavior on *every* target, not just the ones that fault, and
  the optimizer is entitled to exploit it. msodbcsql reaches the same conclusion
  in C++ by qualifying every one of these accesses `UNALIGNED` (MSVC's
  `__unaligned`) — see `Sql/Ntdbms/sqlncli/odbc/sqlccnvt.cpp:1677-1714`, where
  each integer source read from an application buffer is
  `*(UNALIGNED SCHAR *)` / `SHORT` / `LONG` and so on.
- Use `unsafe fn` only when correctness relies on an unverifiable caller
  promise. Otherwise use a safe function with small, justified `unsafe` blocks.
- Use `#[unsafe(no_mangle)]` only in `exports.rs`; keep implementation
  functions in separate modules with `pub(crate)` visibility.

## 6. Ownership and memory

- **Same side allocates and frees.** Whoever produced an allocation owns
  freeing it; the FFI boundary never transfers deallocation responsibility:
  - Rust-allocated memory (`Box`, `Vec`, `String`, anything from
    `Box::into_raw` / `handle_to_raw`) must be freed by Rust via the
    matching `SQLFreeHandle` / `Box::from_raw` path. Never expect the
    caller (DM or app) to `free()` it, and never `mem::forget` it without
    a paired free path.
  - Caller-provided out-buffers (`*mut SQLCHAR` for `SQLGetData`, output
    pointers for `SQLDescribeCol`, etc.) are owned by the caller. Write
    into them, but never `free`, `realloc`, or wrap them in a `Box` —
    doing so hands them to Rust's allocator and corrupts the caller's
    memory.
- Prefer `Box` for single-owner heap objects; use `Arc` only when shared
  ownership is genuinely required.

### 6.1. Application lifetime contracts and bug scope

- Applications must not use a handle after it is freed. `SQLDisconnect` also
  releases associated statements and explicitly allocated descriptors. A
  surviving Driver Manager wrapper does not establish that its old driver
  handle is still usable. See [SQLFreeHandle](https://learn.microsoft.com/sql/odbc/reference/syntax/sqlfreehandle-function).
- Applications own buffer allocation and must preserve buffers while the
  driver still requires them. Do not infer that a concurrent descriptor setter
  returning success makes an earlier outstanding fetch's buffers safe to free.
  See [Allocating and Freeing Buffers](https://learn.microsoft.com/sql/odbc/reference/develop-app/allocating-and-freeing-buffers).
- Crash prevention for freed application handles or prematurely freed buffers
  is not a driver requirement. Do not add global identity, ownership, or
  per-call admission machinery solely to harden those invalid uses.
- Concurrent calls are not automatically misuse: ODBC requires thread safety.
  Before redesigning synchronization for a reported race, establish a supported
  call sequence, what the Driver Manager already enforces, and a reproducer
  with valid submitted handles and buffers retained through call completion.
  A source-level race or the absence of a classic-driver lock alone does not
  establish the application contract. Keep proven internal fixes narrowly scoped.

## 7. Concurrency

- The ODBC spec allows Driver Manager to call functions on the same handle
  from different threads. Protect mutable state with `Mutex` or `RwLock`.
- Keep lock scopes narrow — lock, copy/update, unlock. Never hold a lock
  across an FFI call or I/O operation.
- Handle poison explicitly with `std::sync::Mutex` — see the no-panics
  rule above for the canonical `let Ok(state) = ... else { return SQL_ERROR; }`
  pattern.
- Cancellable statement calls retain a `StatementOperation` until their client
  hand-back and state/diagnostic writes are complete. SQLCancel signals first,
  then waits without holding STMT/DBC locks; new calls wait until cancellation
  finishes. Keep read-ahead cancellation on the interrupted call rather than
  deferring it to `pending_fetch_error`. This completion barrier mirrors
  msodbcsql's post-signal acquisition of `csStmt` (`sqlcmisc.cpp:762-767`).
  A call that can leave a response pending must end through
  `exec_common::finish_operation`, not by dropping the guard: a signal that
  lands after its last read latches the client's token, so the call itself
  abandons the pending response and reports HY008 rather than leaking the
  cancellation into a later call.
  Publish the operation's reserved trace execution under the cancellation
  lock before setting the atomic active bit and publishing its token. SQLCancel binds its trace scope
  when it selects the target under that lock, not from an earlier FFI snapshot.
  Uncontended, untraced calls may admit and complete through the atomic
  operation state. Cancellers and queued operations must set its notification
  bit under the cancellation mutex before checking activity; completion then
  takes the mutex and wakes waiters instead of racing past their registration.
  Keep that bit set across cancellation cleanup and queued-operation handoff.
  Notify the completion condition variable only when a canceller or queued
  operation can be waiting. Track both under the cancellation mutex: the
  canceller count alone cannot prevent missed operation wakeups. Unconditional
  notifications issue a Linux futex wake even on uncontended per-cell calls
  (AB#49498).
  Keep cancellation-timeout publication off per-cell admission. The connection
  attribute setter updates existing execution budgets under the DBC and
  cancellation locks, without taking STMT state locks. Configure the budget
  before deriving new execution children and refresh it before signalling.
  Read the connection's atomic timeout only after taking the cancellation lock,
  so a waiting publisher cannot overwrite a newer budget with an older snapshot.
  Timeout changes must not restart an already-latched settlement deadline.
- Deferred teardown that may block (dropping a runtime waits for its
  `spawn_blocking` work, which a login timeout can abandon inside
  `getaddrinfo` or Kerberos) must not run serially for many owners: one stuck
  owner would hold every later one, and its resources, until it finished. Give
  each owner its own teardown and join them all where the owning handle is
  freed. Test shape: retire one owner whose teardown is held behind a release
  signal, then an idle one, and assert the idle one is reclaimed before the
  release.

### 7.1. Handle hierarchy and locking

ODBC handles form an ownership hierarchy: ENV owns DBCs, and a DBC owns both
STMTs and DESCs. A STMT may associate with a DESC but does not own it. The
Driver Manager (DM) provides serialization guarantees that the driver relies
on; these guarantees were verified against msodbcsql's behavior.

#### 7.1.1. DM guarantees we rely on

- The DM ensures all child handles are freed before freeing a parent:
  all DBCs freed before `SQLFreeEnv`, all STMTs freed before `SQLFreeConnect`.
- `SQLAllocHandle(STMT)` and `SQLFreeHandle(DBC)` cannot race on the same DBC.
  The DM enforces this via the ODBC connection state machine: `SQLAllocStmt`
  requires state C4+ (connected), while `SQLFreeHandle(DBC)` requires state C2
  (disconnected). These are mutually exclusive states, so the DM rejects one
  before it ever reaches the driver. The same logic applies to ENV: `SQLFreeEnv`
  requires no outstanding DBCs, which the DM verifies first. This means the
  parent handle and its mutex are guaranteed alive during child allocation.
- The DM ensures the DBC is disconnected before calling `SQLFreeConnect` via
  call to `SQLDisconnect`, and `SQLDisconnect` automatically drops all
  statements and descriptors.

#### 7.1.2. Locking rules (mirroring msodbcsql)

- **Alloc path**: Lock the parent's mutex to register the new child in its list.
- **Free path**: Lock the parent's mutex to unregister from its child list.
- **Non-I/O statement-option fan-out**: Retain DBC protection through child
  updates and final diagnostics; a copied child-pointer list does not keep
  independently freed statements alive.
- **Lock ordering**: Always lock parent before child (ENV before DBC, DBC before
  STMT or DESC) to prevent deadlocks.
- **DESC is a sibling of STMT, not a child**: a descriptor's parent is the DBC
  (`DescHandle::parent_dbc`), not the statement it happens to be associated
  with — an explicit descriptor can be reassociated across statements, or
  shared by several at once. The free path (`free_desc`, `free_handle.rs`)
  walks DBC → STMT to clear a freed descriptor's association from every
  statement that had it active, so the STMT lock and a DESC lock must never
  nest the other way: **never hold a STMT lock while acquiring a DESC lock**.
  Binding, fetch, execution snapshots, unbinding, and statement-header aliases
  validate and resolve under STMT, then drop STMT before accessing DESC.
  Use `StmtHandle::access_descriptor` for these resolved pointers. Implicit
  descriptors borrow the statement's lifetime without another lock. An explicit
  association is re-resolved under DBC -> STMT, and only DBC remains locked
  through descriptor access; a completed free therefore selects the implicit
  descriptor instead of dereferencing the old pointer. Release this guard before
  network I/O. Its reader check reuses the parent guard rather than relocking it.
  A `live_type` check alone is not a lifetime guarantee
  ([#441](https://github.com/microsoft/mssql-rs/issues/441)). unixODBC's
  `Threading=1` locks STMT and DESC independently, so Windows DM serialization
  is not a portable substitute for this guard.
- **APD before IPD**: `SQLBindParameter`'s `bind_param_records` and
  `exec_common::snapshot_bound_params` are the only places in this crate that
  hold two DESC locks at once. Both lock APD before IPD, and that must stay the
  only order used anywhere both are locked together.
- **`debug_assert!` for DM invariants**: The free path uses `debug_assert!` to
  verify the DM upheld its guarantees (e.g., no outstanding children). These
  fire in debug builds only — in release builds the driver trusts the DM and
  frees unconditionally, matching msodbcsql.

### 7.2. Descriptor writes during a fetch or execute

- The HY010 checks that refuse descriptor writes while a statement fetches or
  executes through the descriptor (`DescHandle::readers_through`) are
  driver-specific (registry entry 26) and advisory, not atomic with the write.
  Do not close that window by holding a STMT lock while taking a DESC lock
  (§7.1), or by a buffer-use protocol justified by an application freeing
  storage early (§6.1).
- An array size and the status array it bounds must not change between the
  reads that pair them. Execute reads both under the APD and IPD locks at
  once. Fetch reads the ARD and IRD in two acquisitions after taking the fetch
  claim, which every setter of either value respects; do not merge them with a
  second two-DESC lock order without a supported call sequence (§6.1).

### 7.3. Prepared parameter definitions

- `LongAsMax` defaults off. Snapshot it with the execution's bindings so
  materialized, streamed, and buffered DAE parameters agree. Preserve cached
  declarations when the connection option changes: msodbcsql changes subsequent
  wire values but does not invalidate the prepared handle. A new prepare selects
  the new declaration. Keep DAE payloads PLP-framed even for legacy declarations.
- Compare SQL definitions during IPD mutation, not APD addresses or conversion
  metadata on every execute. Preserve plans for equivalent `SQLBindParameter`
  calls and APD-only changes. `DESC_CONSISTENT` in msodbcsql controls validation,
  not plan invalidation; its `ParamInfoSnapshot`/`RE_PREPARE` path is the reference.
- Use the shared definition projection for binding, direct IPD fields/records,
  and refinement. Account for partial failed writes and parameter-count changes.
  Release descriptor locks before invalidating the owning statement.
- Keep numeric SQL declarations IPD-based without overwriting the value's wire
  precision/scale. A `SQL_NUMERIC_STRUCT` header is not the prepared declaration.
- No descriptor identity, lifetime counter, or persistent metadata snapshot is
  needed for this sequential cache-invalidation policy.
- Preserve IPD invalidation across synchronous execution's snapshot/stage/restore
  sequence ([#767](https://github.com/microsoft/mssql-rs/issues/767)). Record the
  earliest changed ordinal even while `prepared` is present, and consume it
  before the next execution snapshots bindings. The current execution may
  materialize its old snapshot after a successful edit; clearing invalidation
  during staging or restoration would let that stale declaration survive.
  Apply the marker-count filter to both immediate and deferred invalidation.
  Keep success, failed connection claims, partial descriptor writes, scalar
  staging, and array staging covered without holding locks across network I/O.
  This follows classic `SetIPDRec`'s `ParamInfoSnapshot` / `RE_PREPARE` policy
  (`sqlcdesc.cpp:3341-3374`). Retail 18.7.1.1 (`SQL_DRIVER_VER=18.07.0001`)
  applies an overlapping `SQLSetDescRec` edit to the next execution: measured
  through its direct DLL and Windows DM, which serializes the calls.
- A DAE binding snapshot is not permission to change the live definition while
  the statement is in Need Data. `SQLBindParameter` and associated descriptor
  setters are DM-enforced `HY010` errors in that state (see their
  [diagnostic contract](https://learn.microsoft.com/sql/odbc/reference/syntax/sqlbindparameter-function#diagnostics)).
  Cover valid mutations before DAE starts or after it ends, not a new deferred
  invalidation protocol for out-of-contract rebinding.

## 8. FFI boundary conventions

- Every exported function goes through `exports.rs` as a thin
  `pub extern "C"` wrapper.
- The wrapper calls a `pub(crate)` implementation function that contains
  the real logic.
- **Every FFI implementation function MUST wrap its body in the
  `crate::ffi_entry!` macro.** This is non-negotiable — it is the single
  panic boundary that converts a Rust panic into `SQL_ERROR` instead of
  unwinding across the C ABI (undefined behavior).
  Shape:

  ```rust
  pub(crate) unsafe fn sql_xxx(/* raw args */) -> SqlReturn {
      crate::ffi_entry!(
          "SQLXxx",
          handle,
          debug!(/* all args */, "SQLXxx called"),
          unsafe { sql_xxx_impl(/* raw args */) }
      )
  }

  // Thin unsafe shim: raw pointers -> validated references, then delegate.
  unsafe fn sql_xxx_impl(/* raw args */) -> SqlReturn {
      if handle.is_null() { return SQL_INVALID_HANDLE; }
      let h = unsafe { handle_from_raw::<XxxHandle>(handle) };
      debug_assert_eq!(h.object_type, HandleType::Xxx);
      sql_xxx_safe(h, /* scalar/decoded args */)
  }

  // Safe core: all business logic; only small unsafe out-pointer writes.
  fn sql_xxx_safe(handle: &XxxHandle, /* args */) -> SqlReturn {
      // ...
  }
  ```
- Keep the `*_impl` shim limited to validating handles, converting raw pointers
  to references, decoding input strings, and delegating. Put scalar validation,
  locking, state mutation, and value mapping in the safe core.
- Check Driver Manager-enforced preconditions with `debug_assert!`; do not turn
  them into release-build error paths. Runtime-check application inputs that the
  Driver Manager does not validate.
- Every FFI implementation passes its handle and an entry `debug!` event to
  `ffi_entry!`. Log every argument (pointers with `?`, no dereference). Do not
  emit the entry event before the macro: initialization and correlation must
  precede it, and correlation must survive panic conversion and the return log.
- New execution paths call `trace_context::activate_execution` only after
  accepting the statement execution claim; a rejected concurrent call must not
  replace the active execution's correlation. Propagate context explicitly to
  blocking/native workers with `trace_context::propagate`. Never retain a
  thread-local guard across an independently scheduled future; wrap spawned
  futures with `trace_context::propagate_future`, which scopes each poll.
  Include internal metadata RPCs such as uncached `SQLDescribeParam` when
  identifying execution entry points; cached answers must not activate a new
  result execution.
  Restrict `continues_execution` to result, streaming, and cleanup APIs;
  preparation, configuration, and diagnostics must not inherit a prior `exec`.
  When a successful prepare replaces the result context, clear the stored trace
  execution as well so metadata probes cannot inherit the replaced command's ID.
- Verify diagnostic identifiers against wire bytes and the reference driver's
  API representation. PRELOGIN TRACEID contains connection GUID, activity GUID,
  then sequence, with Microsoft GUID byte order. The ODBC client-connection-ID
  attribute is a GUID **string**, not a binary `SQLGUID`.
- Do not call `crate::init_tracing()` from the `pub extern "C"` wrapper in
  `exports.rs`. `ffi_entry!` already calls it as the first statement inside its
  `catch_unwind` (`src/lib.rs`), so the wrappers stay thin delegates; adding a
  second call would both duplicate initialization and move it outside the panic
  boundary.
- Never call `std::panic::catch_unwind` directly in this crate; always go
  through `ffi_entry!` so the panic-log message, return-code mapping, and
  trailing trace are uniform. Trace work that must not unwind outside a call,
  such as in a thread-local destructor, goes through `report_guarded`.
- **Entry points must work on a thread whose thread-locals are destroyed.**
  Hosts call the driver from `atexit` handlers and C++ static destructors,
  and `exit` on glibc and macOS destroys the calling thread's thread-locals
  first.
  `LocalKey::with` panics there, and a panic while reporting the result
  escapes `catch_unwind` and aborts the process. Use `LocalKey::try_with`
  and degrade on `AccessError`. Report every result through
  `report_guarded`, including on the call whose `init_tracing` installs the
  sink. Install trace subscribers only through `install_subscriber`, whose
  `ThreadTeardownGate` stops dependency thread-locals (fmt buffers, registry
  span stacks, slab thread IDs) from being touched after teardown. A new
  layer with its own thread-locals needs a sentinel armed right after the
  call that first registers them. When the gate drops one half of a paired
  subscriber call, such as a span exit, the other half's per-thread state
  must still be unwound: `thread_local` crate storage passes, uncleared, to
  the next thread that reuses the id. Forward that half while the state it
  unwinds is still alive rather than deferring it: a call forwarded in
  between, such as the span's close, can turn a deferred exit into a no-op.
  A sentinel only covers state the gated path registered first: state that
  other code registered before the thread's first trace is destroyed with no
  sentinel fired. Trace paths must therefore not read such state; std's
  thread handle (`std::thread::current`) is the common case, destroyed
  before `atexit` handlers on macOS and by std's pthread-key cleanup on
  Linux.
  Audit question: can this run after the thread's TLS is destroyed, and does
  every thread-local it reaches — ours or a dependency's — tolerate that?
  Test shape: a child process that really exits and calls the driver from an
  `atexit` handler with each trace sink and each host cleanup order (every
  handle closed early; the connection and open cursor left for the handler;
  the handler freeing them child-first, statement then connection then
  environment, including each state whose free needs a server round trip
  through the async runtime: a result not yet fully read, and an executed
  prepared statement with its cursor closed), including a thread whose first
  driver call is that one; a
  thread-local destructor that calls the driver during thread teardown; a
  pthread-key destructor that runs after std's cleanup key, on a thread that
  never traced; a span held in a thread-local registered at each position
  between the sentinels, checked from inside the holder and followed by a
  fresh thread; and a panicking sink on the call that enables tracing.
  Falsify each guard by removing it.
- **When an entry point answers the same request in more than one place, route
  the answer through one shared function rather than repeating the rule.**

## 9. Types and casts

- Use the explicit FFI aliases (`SqlSmallInt`, `SqlHandle`, `SqlReturn`) rather
  than raw `i16` / `*mut c_void` in business logic. Internal functions that
  return an ODBC status use `SqlReturn` to keep intent clear.
- Avoid `as` casts for numeric conversions — use `TryFrom` / `TryInto` and
  handle the error. `as` silently truncates.
- Pointer casts between handle types must go through the well-defined
  conversion functions in `crate::handles`: `handle_to_raw`,
  `handle_from_raw`, `handle_from_raw_mut`, `free_handle`.

## 10. Testing

- When conversion drops or normalizes input, ask whether declared-length checks
  count application bytes or retained bytes. Cross odd per-call WCHAR lengths
  with exact, short and excess declared totals through the exported DAE calls;
  assert payload bytes, error timing and SQLSTATE independently.
- Platform codec success and error recovery are distinct contracts. Ask whether
  each backend reports the same invalid sequence as an error before sharing an
  expected replacement. Pin fixed input/output bytes per backend and retain
  separate recovery cases; a Linux-only run does not establish Darwin behavior.
- Unit tests for pure logic go in `#[cfg(test)]` modules inside the source file.
- Cover the exported entry point as the application calls it; an inner-function
  test alone does not prove that production traffic reaches the tested branch.
- Allocate ODBC handles in unit tests **only** through
  `crate::test_support::TestHandles`:
  - Use `with_env()`, `with_env_dbc()`, `with_env_dbc_stmt()`, or
    `alloc_extra_stmt()` to get the handle chain you need; access via
    `.env` / `.dbc` / `.stmt`.
  - Never free handles manually — `TestHandles::Drop` frees them
    child-before-parent (the order `SQLFreeHandle` requires). Manual
    `sql_free_handle` calls risk double-frees.
  - If you need a handle shape the constructors don't cover, extend
    `TestHandles` rather than open-coding allocation in the test.
- End-to-end tests that exercise the loadable `.so`/`.dll` through a real
  Driver Manager live in `tests/e2e/` as a CMake-built C++ suite (run via
  `tests/e2e/run_e2e.sh` / `.ps1`).
- An e2e file's header comment lists the tests it verifies and the outcome each
  expects. Add a new test to that list, and when a change alters an outcome that
  sibling files repeat (such as the fresh-statement row each metadata API's file
  carries), grep the siblings and update every copy in the same change.
- Tag any live e2e test that can only assert the observable *outcome* (a value
  round-trips, the connection stays healthy) and cannot see the underlying TDS
  RPC sequence with a `Benefits-from-mock-tds:` comment above the `TEST_F`,
  noting what a byte-level mock TDS server would let it assert (e.g. that an
  `sp_unprepare` / `sp_prepexec` `@handle` drop actually fired). Pin the exact
  behavior with a Rust unit test meanwhile; `grep -rn Benefits-from-mock-tds`
  surfaces every such test to tighten once mock-TDS support lands.
- If an e2e test asserts mssql-odbc-specific behavior the full msodbcsql driver
  does not share (e.g. a Phase-1 "not implemented" response), start it with the
  `SKIP_IF_COMPARING_MSODBCSQL()` macro so it self-skips on the msodbcsql leg of
  a `--compare-with-msodbcsql` run instead of failing the parity binary. That is
  the first of the three reasons the macro is admissible; see §2.1 for the other
  two and for the preference against skipping when the test exists solely to pin
  one registered divergence.
- The Linux distro-container e2e legs (Alpine, Debian, Azure Linux, RHEL 8) run
  only on post-merge builds (`ne(variables['Build.Reason'], 'PullRequest')` in
  `.pipeline/templates/validation-stages.yml`), so PR validation cannot catch a
  host-libc dependency in a test. Probe such a dependency and `GTEST_SKIP()`
  naming the gap, as `client_code_page_test` does through
  `ODBCTestUtils::HasCodePageConverter`, and install what the leg can supply in
  `scripts/dockerentry/odbc-e2e-*.sh`. Before merging, replay the affected leg
  locally in its image against the CI build artifact.
- Bound a live e2e wait or retry loop by a wall-clock deadline that restarts on
  every success, not by a retry count or any budget that accumulates over the
  run. Round-trip latency differs across CI legs (the Linux ARM legs use a
  shared remote SQL host), so a count that passes against a local container
  fails there; see `BusyWait` in `shared_connection_busy_test.cpp`.
- Read a character buffer the driver filled only within its size (`strnlen`, or
  a scan bounded by the array), and fail the test when no terminator is found.
  A regression can leave a sentinel-filled buffer unterminated, and then
  `EXPECT_STREQ`, `strlen` or gtest's failure printer reads past it. Apply this
  to every comparison in the file, not only the one a finding names.
- Write new behavioral e2e tests with `ODBC_TEST_F` (from
  `odbc_concurrent_test.h`) instead of `TEST_F`. The body is unchanged; the macro
  also runs it across threads (`/CrossThread`, `/SharedEnv`, `/SharedStmt`), so
  concurrency coverage comes without a second copy of the test. PR validation
  runs only `/SharedDbc`, and only on Windows; the other modes run in the
  stress pipeline (Windows and Linux, no macOS leg). Linux and macOS compile
  the variants only with `ODBC_E2E_CONCURRENT=ON` (environment, or
  `-DODBC_E2E_CONCURRENT=ON`) when CMake configures.
  - Before review, run the `<name>_mt` entry of a test you add or convert in
    every mode (`MSSQL_ODBC_MT_SKIP_MODES=none`, plus `ODBC_E2E_CONCURRENT=ON`
    on Unix, or the weekly profile filtered to that entry, e.g.
    `--mt-profile=weekly --filter='^<name>_mt$'` /
    `-MtProfile weekly -FilterTests '^<name>_mt$'`):
    PR validation does not cover a test that keeps out of `/SharedDbc`, nor
    any concurrent variant on unixODBC.
  - Keep `TEST_F`, or pick the safe modes with `ODBC_TEST_F_MODES`, for tests
    that change ENV, pooling, or process state, test connect, disconnect, or
    driver loading, create fixed-name permanent objects, free or replace
    `stmt_` or `dbc_` in the body, or rely on `HasFatalFailure()` (concurrent
    workers capture failures per thread, so it cannot see them).
  - A fixture that allocates no statement (`SetUp()` never calls `Connect()`)
    must leave `/SharedStmt` out of its modes: observers have nothing to read.
    The mode fails such a variant with that advice rather than hanging.
  - Derive values from `WorkerToken()` (or `Worker()` and `Iteration()`) when a
    result delivered to the wrong connection must fail the test; constant data
    cannot detect that.
  - Opt into `/SharedDbc` with `ODBC_TEST_F_MODES(..., odbc_concurrency::kAllModes)`
    only when the body changes no connection attributes or transactions, gives
    temporary objects per-worker names (including `#temp` tables and
    procedures, which workers on one DBC share), reads no connection-level
    diagnostics (another worker's call on the DBC clears them), and is safe to
    rerun after a busy retry. A bare assertion on a statement other than
    `stmt_` must stream that statement's diagnostic, so a busy connection is
    retried rather than failed. PR and stress runs execute the mode.
  - Scenarios with no single-threaded meaning (races on one STMT, handle churn,
    faults under load) go under `tests/e2e/tests/multithreaded_tests/`. Size
    them with the harness's `LoadConfig()` and register them with
    `add_odbc_mt_only_test`, which labels them `mt_weekly`: only the weekly
    stress profile runs them.
  - A concurrent failure that msodbcsql passes is a driver bug: file it rather
    than loosen the assertion or the mode.
  - For idle `SQLCancel`, use `CancelIdleStatement()` so `SharedStmt` diagnostic
    observers cannot race unixODBC's unprotected DM diagnostic cleanup or make
    msodbcsql skip the idle cursor close. On Windows the DM lets `SQLCancel`
    bypass its per-handle lock; if a STMT diagnostic read holds `csStmt`,
    msodbcsql's `TryEnter` takes the cross-thread path instead of closing the
    cursor. Keep the gate for both drivers so the parity legs run the same
    interleavings; see `CancelIdleStatement`'s comment and the
    [Driver and Driver Manager facts](../../mssql-odbc/docs/multithreaded-testing-plan.md#driver-and-driver-manager-facts).
    If a body deliberately produces DM errors, hold `diagnostics_mutex_` through those
    probes and a non-mutating call that clears the DM errors. Keep assertions
    and the other observer overlaps; pin driver-level cancellation contention
    in Rust tests rather than relying on this unsafe DM overlap.
- Every new `SQLXxx` function must have at least:
  - A success-path test.
  - A null-output-handle test.
  - An invalid-handle-type or invalid-input test.
- PLP routing is gated by `is_plp()` alone, not size, so an e2e targeting
  `deliver_bound_plp` does not need a large payload. Do not confuse this with
  `PLP_TYPED_MATERIALIZE_LIMIT`, the separate 1 MiB cap on how much a typed
  conversion will materialize (see deviation 7 in the
  [parity decision registry](../../mssql-odbc/docs/parity-deviations.md)).
- Use `cargo nextest` (via `cargo btest`), not `cargo test`.
- Anything process-wide in the lib test binary also runs under the Miri jobs
  (nextest profile `miri-odbc`, on both the Linux and the Windows targets):
  a `#[global_allocator]`, a panic hook, a global subscriber. On Windows,
  std's `System` allocator reads a header before each pointer, and Miri
  rejects that read once a wrapper allocator sits in between. Audit question:
  does a test-only global change alter what every Miri test executes? Gate it
  with `#[cfg(not(miri))]` and give its API a defined result under Miri (for
  example `None` instead of a count). Before pushing, run one `memory_safety`
  test with the CI toolchain for the Windows target. This works from Linux or
  WSL: `cargo +nightly-2026-09-06 miri test -p mssqlodbc --lib --target
  x86_64-pc-windows-msvc -- memory_safety` (`miriToolchain` in
  `.pipeline/templates/validation-stages.yml`).
- Small-stack regressions must connect on the constrained application thread,
  not just execute on it after connecting elsewhere. Include the real Driver
  Manager and cold TLS initialization: a direct Rust call omits their stack cost.
  Keep native-stack concurrency tests intact rather than increasing worker stacks
  to mask an overflow. Use `small_stack_connect_test` with a release driver to
  enforce the 128 KiB budget. Its stack use depends on the CPU: on AVX-512 agents,
  Ubuntu 24.04's OpenSSL runs an AES-GCM routine with a ~1.6 KiB frame that AVX2
  machines never reach. On a host without AVX-512, run the test binary under
  Intel SDE (`sde64 -icx -- small_stack_connect_test`) to exercise that path.

## 11. Performance and FFI data movement

Follow the repository-wide
[Performance and Data Movement guidance](../copilot-instructions.md#performance-and-data-movement).
For ODBC hot paths:

- Direct fixed-width or encoded delivery must preserve the
  [raw-pointer and alignment requirements](#5-unsafe-code).
- Document ownership and synchronization invariants for unsafe optimizations,
  especially `Send` impls involving application buffers.
- Preserve ODBC conversion and truncation reporting when bypassing
  `ColumnValues` materialization.
- Generalizing a fast path (more value types, more targets) can move its
  cheap type or target check from the caller into a non-inlined helper, so the
  helper now runs for every value it then rejects. Audit question: on a
  workload the change does not target, does any new call or check run per
  value or per call? Required test shape: before opening the PR, measure Linux
  callgrind Ir per unit (slope between 1 and 3 repetitions) on at least one
  existing benchmark that reaches the changed dispatch but not the new path, and
  keep its total within noise of the base.
- A delivery fast path that computes its own slot, indicator or octet-length
  pointers repeats address math the general path's tests already pin, so its
  tests must pin that math again. Audit question: does any test drive this
  path with a nonzero `SQL_ATTR_ROW_BIND_OFFSET_PTR`, a row index above 0, and
  split indicator and octet-length pointers? Test shape: displace all three
  pointers by one `SqlLen`, write row 1, assert each value in its displaced
  slot and every other byte untouched, then drop `bind_offset` from each use in
  turn and confirm the test fails.
- The entry-point wrapper (`ffi_entry!`, `traced_entry`, and the trace-context
  scope each call enters) runs on every API call, so anything added there,
  including `#[cold]` or `#[inline]` hints and new guards, is a per-call cost.
  Before and after the change, time a trivial entry point such as
  `SQLGetEnvAttr` through a directly loaded release DLL, with tracing off and
  with tracing on at the default level, and state both deltas in the PR. The
  perf-lab pipelines run with tracing off, so they cannot show the traced cost.
- Treat these as data-path contracts. Preserve them when changing the owning
  path, or update this section and its tests or parity entry in the same change:
  - `SQLExecDirect`, `SQLExecute`, and `SQLMoreResults` wait for the first row,
    end of result, or server error; a row read ahead remains fetchable.
  - Typed PLP retrieval retains unread input across calls, caps materialization
    at 1 MiB, and reports fixed-width C target sizes independently of
    `BufferLength`.
  - Character delivery preserves complete encoded units, embedded NULs, and
    BOM-shaped data. Do not use BOM sniffing to select or alter an encoding.
  - An active PLP value may switch among `SQL_C_CHAR`, `SQL_C_WCHAR`, and
    `SQL_C_BINARY` without re-encoding already converted text or confusing text
    offsets with wire-byte offsets.
  - Release the connection's active-statement claim only after its wire data is
    drained; completed empty results may release it during execute.
    Keep the client in one heap allocation across wire leases: checkout and
    restore must not copy the large client through every rowset's async state.
  - Bound fetch reuses descriptor snapshots and conversion storage across rows;
    do not add avoidable per-row allocation or metadata cloning.
    Across fetch calls, retain only the empty binding vector's allocation and
    rebuild its contents under the ARD lock. Descriptor writes, reassociation,
    and unbinding must remain visible on the next fetch. Only a statement's
    own implicit ARD, APD, IRD, and IPD can bypass the global
    descriptor-liveness lookup, and only by exact pointer equality
    (`StmtHandle::owns_implicit_desc`): they are allocated in
    `StmtHandle::new`, never reassigned, rejected by `free_desc` with `HY017`,
    and freed only when the statement drops. Explicit descriptors use
    `StmtHandle::access_descriptor` to retain the DBC lock through re-resolution
    and descriptor access instead of relying on a check-then-use lookup.
    Keep `RowIssue` and `RowOutcome` within two bytes: converters return the
    compact `ConvError`, mapped to a canonical diagnostic only on failure.
    Carrying a full diagnostic enlarges every successful column conversion
    just to preserve a rare error message (AB#49498).
  - Client encoding is fixed at DBC allocation and inherited by each statement.
    Fetch uses that statement value instead of locking the DBC to refresh it on
    every rowset. The independently mutable warning setting still follows the
    connection setter's statement fan-out.
  - Parameter-array rowsets remain visible in parameter-set order through
    fetch and `SQLMoreResults`. Publish each set's status and the processed
    count at the call where msodbcsql reads its RPC DONE, including
    navigation onto an empty set; hold a completion found by reading ahead of
    a buffered unbound row or past an ERROR token until the call msodbcsql
    would read it. Closing abandons later sets, and any held completion,
    without reporting or re-executing them.
