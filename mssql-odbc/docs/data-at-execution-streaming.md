# Data-at-Execution Streaming

## Overview

The ODBC **data-at-execution** (DAE) protocol lets an application supply large
parameter values incrementally — one chunk at a time — instead of marshalling
the entire value into a buffer before calling `SQLExecute`. This is the
standard mechanism for inserting `VARCHAR(MAX)`, `NVARCHAR(MAX)`, and
`VARBINARY(MAX)` data that may be arbitrarily large.

The call sequence is:

```
SQLPrepare      → prepare the SQL text
SQLBindParameter(…, SQL_DATA_AT_EXEC, …)  → mark param as streamed
SQLExecute      → SQL_NEED_DATA
SQLParamData    → SQL_NEED_DATA  (writes ParameterValuePtr to *ValuePtrPtr)
SQLPutData(…)   → SQL_SUCCESS    (zero or more chunks)
SQLParamData    → SQL_NEED_DATA  (if more DAE params) or SQL_SUCCESS (done)
```

## Supported Types

The bound **SQL type** determines whether data streams as PLP chunks or is
buffered for conversion. `SQL_C_CHAR`, `SQL_C_WCHAR`, and `SQL_C_BINARY` are
accepted according to the parameter conversion matrix. Character transcoding
retains incomplete encoded units between chunks.

| SQL type | Default declaration | PLP payload |
|----------|---------------------|-------------|
| `SQL_VARCHAR` / `SQL_WVARCHAR` / `SQL_VARBINARY` | Bounded type, or MAX at `ColumnSize=0` | Corresponding MAX type |
| `SQL_LONGVARCHAR` | `text` | `varchar(max)` |
| `SQL_WLONGVARCHAR` | `ntext` | `nvarchar(max)` |
| `SQL_LONGVARBINARY` | `image` | `varbinary(max)` |
| `SQL_SS_XML` / `SQL_SS_UDT` | XML / declared UDT | XML / UDT PLP |

`LongAsMax=Yes` changes LONG declarations to their MAX equivalents, not their
streaming strategy or `ColumnSize` bounds. The option is captured when execution
starts so deferred, buffered parameters use the same policy. Fixed-width SQL
types such as `SQL_CHAR`, `SQL_WCHAR`, and `SQL_BINARY` are buffered for ordinary
conversion rather than sent with an incompatible PLP header. When a streamable
DAE parameter comes before a buffered scalar DAE parameter, it streams in place;
the RPC pauses at the later parameter until its chunks have been collected and
converted. If the first DAE parameter is buffered, or a later buffered TVP
requires deferred execution, the sequence is still collected before the RPC
opens.

Bounded variable declarations are narrowed only where their length can be
enforced; legacy type selection does not depend on that narrowing guard.

Other C types (numeric, date/time) and Always Encrypted parameters are not yet
supported via DAE — use the normal bound-value path for those.

## ODBC API Reference

### `SQLBindParameter` — mark a parameter as data-at-execution

Set `StrLen_or_IndPtr` to point to a `SQLLEN` whose value is:

- `SQL_DATA_AT_EXEC` — the data will be supplied via `SQLPutData`, with no
  declared total length.
- `SQL_LEN_DATA_AT_EXEC(length)` — same, but declares the total byte count.
  For a positive `length`, this driver **enforces** the declaration: the bytes accumulated across the
  parameter's `SQLPutData` calls must equal `length` exactly. Over-sending
  fails the offending `SQLPutData` and under-sending fails the `SQLParamData`
  that closes the parameter, both with `22026` (string data, length mismatch),
  and both abandon the execution. Pass `SQL_DATA_AT_EXEC` when the total is not
  known up front. A zero declared byte count is also treated as unspecified;
  it is separate from the binding's `ColumnSize`.

The `ParameterValuePtr` field is used as an opaque application token: it is
written to `*ValuePtrPtr` by `SQLParamData` so the application can identify
which parameter needs data. It does not need to point to a valid buffer.

### `SQLExecute` — detects DAE parameters

When one or more bound parameters have a data-at-execution indicator,
`SQLExecute` starts the TDS streaming RPC and returns `SQL_NEED_DATA` instead
of completing the execution. The connection is held busy for the duration of
the DAE sequence.

### `SQLParamData(StatementHandle, *ValuePtrPtr)` → return code

The function serves two purposes:

1. **First call after `SQLExecute`**: writes the `ParameterValuePtr` of the
   first DAE parameter to `*ValuePtrPtr` and returns `SQL_NEED_DATA`.
2. **Subsequent calls**: closes the current parameter on the wire, then either:
   - advances to the next DAE parameter (`SQL_NEED_DATA`, `*ValuePtrPtr`
     updated) if more remain, or
   - completes the execution and returns the statement result (`SQL_SUCCESS`,
     `SQL_NO_DATA`, or `SQL_ERROR`).

### `SQLPutData(StatementHandle, DataPtr, StrLen_or_Ind)`

Supplies one chunk for the currently-open DAE parameter.

| `StrLen_or_Ind` value | Effect                                    |
|-----------------------|-------------------------------------------|
| `SQL_NULL_DATA` (-1)  | Mark the parameter as SQL `NULL`. No bytes are sent; `DataPtr` is ignored. `HY020` if any earlier `SQLPutData` already supplied a value for this parameter, including a zero-length one. |
| `0`, `DataPtr` non-null | A present, zero-length value contribution. No bytes go on the wire, but the parameter is now committed to a value and can no longer become `NULL`. |
| `0`, `DataPtr` null   | Equivalent to `SQL_NULL_DATA`, matching msodbcsql. |
| Positive integer _n_  | Send `DataPtr[0..n]` as the next chunk. `HY020` if the parameter was already marked `NULL`. |
| `SQL_NTS`             | Send `DataPtr` up to its NUL terminator (`u16` units for `SQL_C_WCHAR`). `HY009` if `DataPtr` is null. |
| Other negative        | `HY090` (invalid string or buffer length). |

`SQLPutData` must be called **at least once** for every parameter the DAE
sequence opens: the `SQLParamData` that closes a parameter returns `HY010` if
no chunk call was made. An intentionally empty (but non-`NULL`) value therefore
needs one `SQLPutData` call with a non-null `DataPtr` and length `0`.

## C Example

```c
SQLHSTMT hstmt;
SQLLEN   ind = SQL_DATA_AT_EXEC;
char    *token = (char *)1;   /* opaque app token, not a real pointer */

SQLPrepare(hstmt, "INSERT INTO docs(content) VALUES (?)", SQL_NTS);
SQLBindParameter(
    hstmt,
    1, SQL_PARAM_INPUT,
    SQL_C_CHAR, SQL_VARCHAR,
    0, 0,
    token,          /* ParameterValuePtr — returned by SQLParamData */
    0,
    &ind);

SQLRETURN rc = SQLExecute(hstmt);
if (rc != SQL_NEED_DATA) { /* handle error */ }

char *p;
while ((rc = SQLParamData(hstmt, (SQLPOINTER *)&p)) == SQL_NEED_DATA) {
    /* p == token (the ParameterValuePtr we supplied at bind time) */
    const char *chunk = "Hello, ";
    SQLPutData(hstmt, (SQLPOINTER)chunk, strlen(chunk));
    const char *chunk2 = "world!";
    SQLPutData(hstmt, (SQLPOINTER)chunk2, strlen(chunk2));
    /* Calling SQLParamData again will close this param */
}
/* rc is now SQL_SUCCESS or SQL_ERROR */
```

## Mixed Parameters

A statement can mix DAE and regular parameters. Regular parameters are
converted from their bound buffers at `SQLExecute` time; DAE parameters are
streamed afterwards in their original `@P1..@Pn` order.

```c
SQLLEN  ind_name = SQL_NTS;
SQLLEN  ind_body = SQL_DATA_AT_EXEC;
char    name_buf[64] = "my-document";
char   *body_token = (char *)2;

SQLPrepare(hstmt, "INSERT INTO docs(name, body) VALUES (?, ?)", SQL_NTS);
/* @P1 = name — regular, bound-value parameter */
SQLBindParameter(hstmt, 1, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR,
                 0, 0, name_buf, sizeof(name_buf), &ind_name);
/* @P2 = body — data-at-execution */
SQLBindParameter(hstmt, 2, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR,
                 0, 0, body_token, 0, &ind_body);

rc = SQLExecute(hstmt);   /* → SQL_NEED_DATA */
/* SQLParamData will point to body_token (only @P2 is DAE) */
```

## Implementation Notes

### TDS Streaming

When DAE parameters are detected, the entry point calls into the TDS client
with the full parameter list (materialized params carry real values; DAE params
carry `data_at_exec()` placeholders). This writes the RPC header plus the
parameters before the first DAE one, then suspends the message in the
`StreamedWriteState` machine.

Which RPC that is depends on the entry point, and streaming does not change the
choice:

| Entry point | TDS call | RPC |
|---|---|---|
| `SQLExecute`, first execute | `begin_execute_prepared` | `sp_prepexec` |
| `SQLExecute`, handle already cached | `begin_execute_prepared` | `sp_execute` |
| `SQLExecDirect` | `begin_sp_executesql` | `sp_executesql` |

A data-at-execution parameter therefore does not cost a prepared statement its
plan: the streamed values go into the same procedure a materialized execute
would have used, so one prepare serves every later execute whether or not that
execute streams. This matches msodbcsql, which selects the procedure purely on
whether the statement is prepared and treats DAE as orthogonal, parking a
half-written `sp_prepexec` / `sp_execute` RPC the same way this driver does.
`SQLExecDirect` has no plan to preserve, so it stays on ad-hoc `sp_executesql`.

`sp_prepexec` returns its `@handle` as a RETURNVALUE that trails the result set.
The client reserves an id while building the request but assigns it to the
statement only when the complete message is sent, before reading the response.
The same boundary consumes the orphan carried in the by-reference `@handle`
and removes its cached encryption metadata. Cancelling the parked request
retains the orphan without leaving an inert statement id that could overwrite
it on the next rebind. `cancel_streamed_write` and `abort_streamed_write` disarm
the pending capture; leaving it armed would divert an unrelated RPC's first
return value into the handle map.

`SQLPutData` calls `TdsClient::write_streamed_chunk` (or
`write_streamed_null`). `SQLParamData` calls
`TdsClient::end_execute_prepared_param` with the sequence's plan and orphan, or
`end_streamed_param` for an ad-hoc request. Both write the PLP terminator, then
the bound parameters up to the next DAE one, and either open that parameter's
header or finalise and send the packet.
Prepared ownership is restored to the sequence even on error: a final packet
may reach the server before a timeout or response error is reported.

### Table-Valued Parameters

A TVP supplied at execution is a streamed table parameter
(`RpcParameter::data_at_exec_table`) whose header and column metadata go out
when the request reaches it. `dae_tvp.rs` then walks its tokens: bound cells are
converted and written in short runs with `write_streamed_tvp_cells`; a DAE cell
of an unbounded same-family MAX column is opened with `begin_streamed_tvp_cell`,
receives `SQLPutData` chunks through `write_streamed_chunk`, and closes with
`end_streamed_tvp_cell`; other DAE cells are collected and converted at close,
like the materialized table. A zero row-control count, or the cursor leaving a
fixed-row table, closes it with `end_streamed_param`. Tokens behind the cursor
are discarded as each refilled batch begins. A table that must wait for a later
buffered parameter is collected and materialized by `rebuild_deferred_params`
instead (see [Driver Guide](driver-guide.md)).

### Parameter Order

Any parameter may be data-at-execution, in any position, freely interleaved
with ordinary bound parameters. `build_named_params` decides per marker,
so a `SELECT ? + ? + ?` with only the middle parameter streamed is supported
(`DataAtExecutionInterleavesWithBoundParams` covers exactly that).

Both streamed entry points send and declare every parameter in bound order, as
msodbcsql's `AddRPCUserParameters` does: a bound parameter after a DAE one is
written when that DAE value closes. Values are unnamed and bind by ordinal, so
a later `sp_execute` or parameter array against the plan binds correctly
(AB#50084). The `SQLParamData` token sequence follows ascending parameter
number. A buffered scalar DAE value following a streamed value has its target
SQL declaration written from the execute-time binding metadata; its converted
value is inserted only when its token closes.

### State Lifecycle

| State | Flags |
|-------|-------|
| After `SQLExecute` (DAE detected) | `EXEC_STARTED \| NEED_DATA` |
| After first `SQLParamData` | `EXEC_STARTED \| NEED_DATA` |
| After `SQLPutData` | `EXEC_STARTED \| NEED_DATA` |
| After final `SQLParamData` completes | `EXEC_CONTEXT` (cursor) or idle |
| On error | all flags cleared, connection returns to idle |

The wire lease (the checked-out `TdsClient`) is held in the statement's
`StmtState::dae` alongside the prepared plan and orphaned handle the sequence
suspended. The DBC's wire stays checked out and reserved by the statement, so
other statements see the connection as busy.

### Error Recovery

Write failures end the streamed request. A failure while closing a parameter
retracts an incomplete message where possible; an unrecoverable write or
response failure closes the transport. A server error answering the completed
request, such as a TVP that does not match its table type, is read like any
response and keeps the session, as it does for a materialized execute. Usage
errors leave the stream available for correction or cancellation. For errors
propagated to the application, the ODBC layer:

1. Clears all DAE state (`take_dae`).
2. Restores the prepared plan and any unconsumed orphan so `SQLExecute` can be
   retried, including when `end_execute_prepared_param` failed after sending.
3. Returns the client to idle and posts the TDS error.

The application receives `SQL_ERROR` with an appropriate diagnostic.

The in-flight request is lost, but the session is not. `abort_streamed_write`
clears the open-batch flag before dropping the transport, and the ODBC layer
returns the client to the connection rather than discarding it, so the next
execute reaches `check_and_reconnect`, observes the dead socket, and replays the
session state onto a fresh login. Idle Connection Resiliency is on by default
(`connect_retry_count = 1`), so this needs no connection-string opt-in. This is
the same lazy recovery msodbcsql performs in `GetBatchCtxOrRecover`
(`sqlctokn.cpp:4088`), which likewise runs at the top of the next API call
rather than at failure time. Recovery is declined while a transaction is open
(`is_recovery_possible`), so a DAE sequence that dies inside an explicit
transaction does end the connection.

### Cancellation

`SQLCancel` during a DAE sequence discards the parked request via
`TdsClient::cancel_streamed_write`, restores the prepared plan, and returns the
client to idle, releasing the statement from the Need Data state. This is the
only way out of Need Data that does not involve completing or failing the
sequence.

The request is retracted at the protocol level, so the connection stays usable
and `SQL_ATTR_CONNECTION_DEAD` still reports `SQL_CD_FALSE`. Matching msodbcsql,
the retraction depends on how much has escaped: a request still buffered in the
client is dropped locally with no bytes sent, and one that is partially sent is
terminated with an `EOM | IGNORE` packet so the server discards it, after which
the `DONE` it answers with is drained. Only if that handshake itself fails is
the transport closed, since the request is then neither complete nor
retractable.

The same path unwinds a sequence the driver rejects (`22026`, `HY020`,
`HY010`), so a misused API call does not cost the application its connection
either.

Cross-thread cancellation also covers an active `SQLPutData` or `SQLParamData`.
The interrupted call owns cleanup and reports `HY008`; SQLCancel signals first
and waits for its final client/state hand-back. Calls which only buffer data or
advance to the next parameter still observe cancellation before publishing
completion, so they cannot leave a cancelled sequence parked in Need Data.
An existing call error keeps its diagnostic while cancellation releases DAE.

A packet write already in progress is allowed to finish within the cancellation
budget. Cleanup then discards an unsent request, withdraws a partially sent
request with `EOM | IGNORE`, or sends ATTENTION for a complete request. If the
packet cannot finish, the driver retires the transport without writing IGNORE,
ATTENTION, or TLS shutdown onto an uncertain record.

`SQL_ATTR_CONNECTION_TIMEOUT` selects the cancellation budget in seconds;
zero uses msodbcsql's 120-second default. Explicit cancellation reads the current
attribute, including changes after execution started. The deadline is shared
by pending-packet completion and subsequent withdrawal/acknowledgement, rather
than restarted at each phase. Query-timeout cleanup uses the same configured
budget without changing the query timeout itself. Non-ODBC TDS callers that
do not configure a cancellation budget retain the existing defaults. This does
not implement the attribute as a general network-I/O timeout.

## Limitations (Phase 1)

- Only `SQL_C_CHAR`, `SQL_C_WCHAR`, and `SQL_C_BINARY` C types are supported for
  DAE streaming.
- Always Encrypted columns cannot use the DAE path.
- Output parameters cannot be DAE.
- A DAE sequence that fails on the wire (rather than being cancelled or
  rejected) loses the request and the socket, because a request interrupted by a
  send or receive failure cannot be retracted with `EOM | IGNORE`. The session
  itself survives: the next execute reconnects transparently, as described under
  Error Recovery. Recovery is declined while a transaction is open.
- The `SQL_NULL_DATA`-after-chunks case is caught by the unixODBC 2.3.9 driver
  manager first, which returns `HY011` before the driver is reached. The driver
  guard still posts `HY020` per the spec for callers that bypass that driver
  manager. The opposite direction (a chunk after `SQL_NULL_DATA`) is not
  intercepted and surfaces the driver's `HY020`.
