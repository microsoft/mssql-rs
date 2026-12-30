# ODBC driver configuration and behavior

Configuration, application-visible behavior, and migration notes for
[`mssql-odbc`](../README.md). For build instructions and driver status, start
with the README. Deliberate departures from Microsoft ODBC Driver for SQL
Server are recorded in the [parity registry](parity-deviations.md).

## Connection defaults

Use `SQLDriverConnectW` with an explicit connection string; stored DSN resolution
through `SQLConnectW` is not implemented. `SQLConnectW` quotes ODBC metacharacters
in its DSN, user, and password arguments so they remain literal values, not
additional connection attributes.

Eligible TCP connections use MultiSubnetFailover (MSF) by default. Set
`MultiSubnetFailover=No` in a connection string or
`SQL_COPT_SS_MULTISUBNET_FAILOVER=SQL_IS_OFF` before connecting to opt out.
The attribute takes precedence over the keyword. Set
`MSSQL_RS_MULTISUBNET_FAILOVER_DEFAULT=false` before application startup for a
deployment or application-wide default; explicit connection settings still
win. The default freezes on first use, including an inherited MSF attribute
read, so configure it before loading pools or opening connections.

Explicit non-TCP transports and named instances requiring SQL Browser retain
their existing paths when MSF is inherited. On Windows, local targets without a
protocol or port also retain the shared-memory-first path, including instances
with TCP/IP disabled. `MultiSubnetFailover=Yes`, `tcp:`, or a port explicitly
selects TCP instead. MSF-on connections reject hosts
with more than 64 addresses rather than ignoring part of the address list.
`TransparentNetworkIPResolution=Disabled` and `SQL_COPT_SS_TNIR=SQL_IS_OFF`
are compatibility no-ops; enabling TNIR is unsupported (`HYC00`).
Driver Managers can cache pre-connect attribute setters, deferring driver
validation until connect; a successful cached set is not driver acceptance.
**TNIR Disabled does not disable MSF.** See the
[shared connection policy and migration guide](../../mssql-tds/docs/connection-behavior.md#connection-policy-and-migration)
for the full precedence and applicability rules.

## Registered application ID

Before connecting, pass `SQL_COPT_SS_REGISTERED_APPLICATION` (1406) to
`SQLSetConnectAttr`. The ID identifies the application in the login User Agent;
it does not change the application name. Pass the number itself, not its address:

```c
SQLSetConnectAttr(dbc, SQL_COPT_SS_REGISTERED_APPLICATION,
                  (SQLPOINTER)(SQLULEN)SQL_REGISTERED_APPLICATION_PYTHON_DJANGO,
                  SQL_IS_UINTEGER);
```

All unsigned 16-bit values are valid. Zero clears the ID and is the default.
`SQLGetConnectAttr` returns a `SQLUSMALLINT` (two bytes). Pass
`SQL_IS_USMALLINT` as `BufferLength`, especially for ANSI calls: with a
positive buffer size the Windows Driver Manager treats the result as text
and can change both its value and its length. The driver rejects
out-of-range values with `HY024` and changes while connected with `HY011`,
leaving the previous ID intact. The ID survives disconnect on the same driver
handle. Set it before each connect if the Driver Manager replaces that handle
(as unixODBC can). There is no connection-string keyword.

If your SDK lacks the definitions, use these C identifiers and values:

| Identifier | Value |
| --- | --- |
| `SQL_REGISTERED_APPLICATION_UNKNOWN` | `0x0000` |
| `SQL_REGISTERED_APPLICATION_PYTHON` | `0x0001` |
| `SQL_REGISTERED_APPLICATION_PHP` | `0x0002` |
| `SQL_REGISTERED_APPLICATION_PYTHON_DJANGO` | `0x0003` |
| `SQL_REGISTERED_APPLICATION_SQLCMD` | `0x0004` |
| `SQL_REGISTERED_APPLICATION_BCP` | `0x0005` |
| `SQL_REGISTERED_APPLICATION_PYTHON_SQLALCHEMY` | `0x0006` |
| `SQL_REGISTERED_APPLICATION_SSCM` | `0x0007` |
| `SQL_REGISTERED_APPLICATION_DYNAMICS` | `0x0008` |
| `SQL_REGISTERED_APPLICATION_SQLSRV32` | `0x0009` |

## JSON feature negotiation

ODBC connections advertise JSON feature version 1 in LOGIN7. A server
acknowledgement of version 1 enables the capability; version 0 or an omitted
acknowledgement leaves it disabled without failing the connection. Invalid
acknowledgement lengths or versions fail login through the existing `08001`
connection diagnostic path.

The native driver's `feature/JsonFeature` test suite rejects version 0 and
expects `HY000` for malformed acknowledgement payloads. This negotiation slice
preserves the existing Rust disabled-version and login-diagnostic behavior;
it does not establish full native negotiation parity. Those differences remain
follow-up work under
[the JSON capability task](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50718).

The negotiated value belongs to the TDS client's current physical session,
not an independently cached ODBC flag. A new login after routing, reconnect,
or session recovery supplies a fresh value. A connection-pool reset does not
renegotiate it. Connection tracing includes `json_version`.

Native JSON result columns report `SQL_SS_JSON` (`-157`) with type name `json`,
unlimited length (`0`), quoted literals, and `SQL_PRED_NONE` searchability.
`SQLGetDescFieldW` returns `SQL_DESC_CASE_SENSITIVE` as false in a four-byte
`SQLINTEGER`, with an output length of `4`.
`SQL_C_DEFAULT` resolves to `SQL_C_WCHAR` at both supported ODBC versions.
`SQLGetData` and bound fetch accept narrow text, wide text, and raw UTF-8 binary
delivery, including PLP chunking and NULL indicators; other C targets report
`07006` without consuming the row or value, including before fetch, after the
value is consumed, or after advancing to a later column. A native JSON result
without a current-session JSON acknowledgement reports `08S01` and retires the
physical connection, so its unread response cannot contaminate another request.
`SQL_ATTR_CONNECTION_DEAD` then reports `SQL_CD_TRUE`, and subsequent execution
also reports `08S01`.

Native scalar parameters accept `SQL_SS_JSON` (`-157`) with `SQL_C_CHAR`,
`SQL_C_WCHAR`, or `SQL_C_BINARY`; `SQL_C_DEFAULT` resolves to `SQL_C_WCHAR`.
Input, bound output, input/output, and typed NULLs use the native TDS JSON type.
`ColumnSize` does not narrow a JSON declaration. SQL Server validates JSON
syntax; the driver does not parse JSON documents.
Materialized inputs use PLP chunks of at most 4 GiB - 1 byte; empty input sends
only the terminator. Server JSON size limits still apply.

Character inputs use the connection's client encoding for `SQL_C_CHAR` and
UTF-16LE for `SQL_C_WCHAR`, then transmit UTF-8. UTF-8 client `SQL_C_CHAR`
and native `SQL_C_BINARY` inputs preserve opaque bytes, leaving malformed
UTF-8 to SQL Server. Output lengths count bytes in the selected C encoding;
outputs become available after all procedure results have been consumed.
An incomplete terminal code-page character in a bound non-UTF-8 `SQL_C_CHAR`
input reports `22018` instead of substituting a replacement character.
Truncated UTF-8 `SQL_C_CHAR` outputs preserve the native driver's byte-oriented
prefix, which can end inside a character; wide outputs avoid splitting surrogate
pairs. Both report `01004`.

JSON input data-at-execution supports `SQLParamData`/`SQLPutData`, including
UTF-8 and UTF-16 characters split across chunks. An unfinished UTF-16 character
at parameter close returns `22026` and abandons the sequence. Non-UTF-8
`SQL_C_CHAR` JSON is buffered until complete because the client code-page
decoder is not incremental; a partial terminal code-page character also returns
`22026` before decoding. Other streamable JSON inputs retain chunked delivery.

`SQL_PARAM_OUTPUT_STREAM` and `SQL_PARAM_INPUT_OUTPUT_STREAM` remain unsupported
(`HYC00`). Materialized truncated outputs report the complete converted length;
native unknown-length PLP output's `SQL_NO_TOTAL` behavior is not yet preserved.
These are implementation gaps for tasks 50720/50721, not deliberate deviations.
JSON TVP columns use a separate [text transport](#json-table-valued-parameter-columns),
never native JSON TVP metadata.
Unsupported numeric and temporal C-type bindings retain the existing `HYC00`
conversion policy.
Selected reference scenarios are ported from msodbcsql `feature/JsonFeature`
at `88c4dd572852d225448b61173fe56fd59ab22e4c`. Native comparison requires a
JSON-enabled reference driver and SQL Server. No retail parity is claimed.

### Catalog discovery

`SQLColumns` and `SQLGetTypeInfo` select `sp_columns_170` and
`sp_datatype_info_170` when the current session acknowledged JSON or negotiated
VECTOR support, matching msodbcsql `feature/JsonFeature`'s
`sqlcdd.cpp::UseKauaiCatalogProcedures`. Without either acknowledgement they
use the existing `_100` procedures. VECTOR remains off by default, but JSON
acknowledgement alone selects `_170`; requesting a feature without its server
acknowledgement does not.

A missing modern procedure (server error 2812) retries its `_100` counterpart.
The negative cache is independent for columns and type information, keyed by
the exact effective database name and physical session. Switching databases
selects that database's entry; reconnect and recovery discard old-session
entries. Empty catalog arguments use the current database, and escaped catalog
names use the same unescaping as procedure qualification. Recovery login
warnings survive connection-change reselection and missing-procedure fallback;
the existing qualified-to-unqualified retry discards the failed attempt's
warnings.
Permission errors, transport failures, timeouts, and empty results
are not cached as missing procedures. Both the missing-procedure fallback and
the qualified-to-unqualified retry share the original query timeout budget.
Exhaustion before the `_100` fallback reports `HYT00` without sending it;
exhaustion before the unqualified retry retains the qualified server error.
See [parity deviation 20](parity-deviations.md#deliberate-deviations).

Catalog rows are returned unchanged: an older procedure may omit native JSON
even on a JSON-capable connection. `SQLGetTypeInfo(SQL_SS_JSON)` is a valid
filter, including when the server returns no rows. Table-type and linked-server
catalog dispatch remain outside the implemented catalog surface.

This follows the procedure selection and 2812 fallback in msodbcsql's
`sqlcdd.cpp` (`DoDD`, `SQLGetTypeInfoW`, `CatalogProcedureIsMissing`) on
`feature/JsonFeature`, read at commit
`3f85a26073051fe14fb1c1da19d18211d1bdb95e`. Source evidence is not a measured
retail-driver parity claim. Native JSON comparison requires a JSON-enabled
reference build; retail Driver 18 is not a substitute.

Negotiated native JSON support and JSON TVP transport are distinct: TVP
columns always use the text representation described below.

## JSON table-valued parameter columns

Bind JSON columns as `SQL_SS_JSON` while the TVP is the parameter focus.
Their descriptors retain that type; the TVP wire metadata and values use
`nvarchar(max)`, including NULLs, regardless of JSON negotiation,
`ColumnSize`, or `LongAsMax`.

`SQL_C_CHAR` uses the connection's client encoding, `SQL_C_WCHAR` uses
UTF-16LE, and `SQL_C_BINARY` uses UTF-8, not UTF-16LE or the client code page.
`SQL_C_DEFAULT` resolves to `SQL_C_WCHAR`. Like ordinary TVP text, CHAR input
uses non-strict client decoding, preserving the platform codec's output and
substituting its default character when it reports invalid input. WCHAR input
copies complete UTF-16 code units, including unmatched surrogates, and drops
an odd trailing byte from a bound value or each `SQLPutData` contribution.
`SQL_LEN_DATA_AT_EXEC(n)` still counts all application-supplied bytes, including
those dropped trailing bytes; a total other than `n` fails with `22026`.
Invalid binary UTF-8 fails with
`22018`. SQL Server validates JSON syntax.

Unix legacy-code-page recovery follows the native converter: when iconv
reports an invalid sequence, recovery can consume the following non-NUL byte,
even in a single-byte code page. For example, on glibc CP1253 bytes `D2 78`
become `?`, not `?x`. Darwin's system codec can instead discard an invalid
sequence without reporting an error: CP932 bytes `61 82 20 62` produce `ab`.
Do not rely on malformed CHAR input preserving subsequent bytes.

These rules follow the descriptor rewrite in native `feature/JsonFeature`'s
`sqlcmisc.cpp` and `sqlccmd.cpp`, at the revision cited above, rather than
scalar JSON validation. They are source-aligned, not measured retail parity;
the comparison requirements are in the [testing guide](testing.md).

Column-wise and row-wise bindings share the existing TVP layout rules.
Each JSON DAE cell is buffered until complete, then converted and written into
the streaming table. A deferred execution can collect the table before opening
its RPC. Narrow characters and surrogate pairs may be split across
`SQLPutData` calls, but individual WCHAR code units must remain whole.
Wide DAE input
transfers its existing UTF-16LE allocation to the table value without an
intermediate UTF-8 representation.

## Connection-operation timeouts

`SQL_ATTR_CONNECTION_TIMEOUT` bounds connection-scoped network requests,
including pooled reset, isolation and autocommit changes, transaction completion,
and cancellation settlement when those operations close pending cursors.
Cursor cleanup abandons unfinished server work rather than draining it.
Zero leaves request I/O unlimited and uses the default cancellation budget.
Cancellation settlement and a pool's replacement login can add time; this is not
an end-to-end pool-checkout deadline. A connection that cannot finish cancellation
is retired rather than returned with an unsynchronized response stream.

## Idle session recovery diagnostics

When the driver detects a broken connection before sending a statement, read
all records with `SQLGetDiagRec`. Within one second of a server response the
driver skips the idle probe, so a new disconnect can surface as `08S01` before
the next command attempts recovery. Exhausting transient retries reports `08S01`
(communication link failure) followed by `IMC01`. If the recovery deadline
expires or leaves too little time for the next retry interval, the driver
reports `HYT00` alone. A later command can try recovery again.

The driver does not retry permanent login errors. For example, SQL Server
error 18456 returns `28000` rather than `IMC01` (see
[parity deviations](parity-deviations.md), entry 56).

If a replacement login fails validation, the record after `08S01` identifies
a missing recovery acknowledgement (`IMC02`), a changed TDS version (`IMC03`),
a changed server major version (`IMC04`) or a changed encryption level (`IMC07`).
A MARS mismatch reports only `08S01`. In all five cases, subsequent commands
that require recovery return `IMC06` alone without another login. Reconnect
before issuing more commands.

An active transaction, an open batch or server state that prevents recovery
leaves the communication failure at `08S01` without a recovery detail.

## Descriptors

Binding and descriptor APIs share the same records. Freeing an explicit
descriptor restores associated statements' implicit descriptors. Application
buffers must remain valid until outstanding operations finish.

IPD SQL-definition changes take effect on the next prepared execution, including
edits overlapping a synchronous execution. Equivalent definitions and
application-buffer-only changes retain cached plans. During Need Data, complete
or cancel the data-at-execution sequence before changing bindings.

## Vectors

Native vector negotiation is disabled by default. Set
`VectorTypeSupport=v1` for FLOAT32 or `VectorTypeSupport=v2` for FLOAT32 and
FLOAT16 before connecting. The case-insensitive keyword also accepts `off`.
Alternatively, set `SQL_COPT_SS_VECTOR_TYPE_SUPPORT` (1405) with a wide
string given by an explicit byte length or `SQL_NTS` (another negative length
reports `HY090`); an explicit attribute overrides the keyword.
The getter returns the selected mode as a four-byte integer (`off=0`,
`v1=1`, `v2=2`), not the server's negotiated capability. Invalid modes report
`HY024`; changes after connecting report `HY011`.

Native columns report `SQL_SS_VECTOR`. `SQLDescribeCol` and descriptor
lengths use `sizeof(SQL_SS_VECTOR_STRUCT) + dimensions * sizeof(float)`.
Scale carries the base type (`0=FLOAT32`, `1=FLOAT16`), and the display size is
18 characters per dimension. FLOAT32 supports up to 1998 dimensions; FLOAT16
supports up to 3996.

`SQL_CA_SS_VECTOR_DIMENSION` (1239) reports a result column's dimensions: the
IRD's `SQLGetDescField` returns an `SQLINTEGER`, and `SQLColAttribute` returns
them through its `SQLLEN` numeric attribute. On the IPD and application
descriptors it is a `SQLSMALLINT` that reads 0 on a new binding; setting it
stores the value without changing the parameter declaration, and setting it on
an application record unbinds that record, as in msodbcsql. Rebinding resets
the application value to 0 but keeps the IPD value. After execution the IPD
reports the dimensions declared for each parameter the statement's markers
use, which for a parameter array come from the first set's struct, as in
msodbcsql. A struct whose `BufferLength` does not match its size fails with
`22027` and is not recorded. A prepared statement keeps the vector shape it
first executed with until `ColumnSize` or `DecimalDigits` changes, so bind
the new size to send another dimension; msodbcsql keeps the first shape even
then (parity registry entry 53). A re-execute of that prepared statement sends
no declaration and leaves the IPD dimension as it is. A vector bound past the markers keeps its value. An execution
refused before its request is built, such as one on a busy connection, leaves
the IPD unchanged; as in msodbcsql, a FLOAT16 vector refused with `22031` on a
v1 session still records its dimension. Pass `SQL_IS_SMALLINT` as the `BufferLength` when
setting it: an ANSI application on unixODBC otherwise has the Driver Manager
treat the value as a string.

Both base types exchange **float32 application elements**, including FLOAT16.
The C struct contains a SQLSMALLINT dimension, an integer base type, and a
pointer to the float array (16 bytes on x64). Input bindings using
`SQL_C_SS_VECTOR` or `SQL_C_BINARY` supply that struct and external array.
Native output fills the caller's external array; binary output writes the
struct followed by contiguous floats and points the struct at those floats.
Column-wise native parameter arrays advance by the struct size, not the
total element-buffer length.

Vector retrieval is whole-value, not chunked: inadequate capacity reports
`22027` and `SQLGetData` may be retried with a larger buffer. Invalid
dimensions, base types, and NULL element pointers report `22028`, `22029`,
and `22030`. Sending FLOAT16 when the server acknowledged only vector v1
reports `22031`. `SQLBindParameter` rejects `SQL_SS_VECTOR` with `07006` when
the session did not negotiate vectors, and rejects character C types for
vector parameters in every mode. Retrieving a native vector as text is also
restricted (`07006`). With negotiation off, the server returns vector columns
as JSON text through the ordinary character paths.
Vector DAE accepts one struct contribution and snapshots its external array
during `SQLPutData`, so the application may release it afterwards.

Python bulk copy remains the existing pycore/TDS path, not an ODBC `bcp_*`
API. Its source-base-type policy and Arrow support require the corresponding
Python/pycore bulk-copy implementation; enabling ODBC vectors does not
replace that dependency.

## Data-at-execution parameters

PLP-capable values supplied through `SQLParamData`/`SQLPutData` are streamed to
SQL Server as chunks rather than retained as a complete value. This includes
`varchar(max)`, `nvarchar(max)`, `varbinary(max)`, XML, and CLR UDT parameters.
Character input is transcoded incrementally when its application and wire
encodings differ. XML uses UTF-16LE on the wire and is normalized to exactly one
leading byte-order mark; CLR UDT chunks remain their opaque serialized bytes.

Streamable parameters are sent in `SQLParamData` token order. If a streamable
parameter precedes a buffered scalar DAE parameter, the earlier value streams
before the later value is collected; the RPC pauses at the buffered parameter
until its value has been converted and can be written. Memory therefore follows
the active conversion and packet buffers plus the values that require whole-value
conversion, rather than retaining earlier streamable LOBs. If the first DAE
parameter is buffered, or a later buffered TVP requires deferred execution, the
driver still collects the sequence before opening the RPC. Validation that
depends on the completed value can occur during `SQLPutData` or when
`SQLParamData` closes the parameter rather than at bind time.

TVP rows supplied at execution stream into the open request: bound cells are
written as each batch is supplied, an `SQL_DATA_AT_EXEC` cell of an unbounded
`varchar(max)`, `nvarchar(max)`, or `varbinary(max)` column (same-family C type)
streams its chunks, and any other DAE cell is collected for that cell only and
then written. For a table supplied in batches, the driver keeps only the current
batch's row-control and cell tokens, so its memory follows the batch size rather
than the table size. An error after rows have been sent withdraws the request;
SQL Server never executes a partial table.

The ordering rule above applies to tables too: a TVP before a buffered scalar
DAE parameter is collected whole and sent with the deferred execute. So is a TVP
whose type name or column metadata cannot be resolved at execute time; its
diagnostic is reported when the table is materialized.

See [Data-at-Execution Streaming](data-at-execution-streaming.md) for the call
sequence, examples, and supported conversions.

## Legacy LOB parameters

`SQL_LONGVARCHAR`, `SQL_WLONGVARCHAR`, and `SQL_LONGVARBINARY` parameters use
`text`, `ntext`, and `image` by default, including typed NULLs. Set
`LongAsMax=Yes` in the connection string, or set `SQL_COPT_SS_LONGASMAX` to
`SQL_XL_ON`, to use `varchar(max)`, `nvarchar(max)`, and `varbinary(max)`.
Explicit connection attributes take precedence over the keyword.

TVP columns always use the corresponding MAX types, including NULL and DAE
cells, regardless of `LongAsMax`.

**Migration note:** earlier alpha builds always substituted MAX types. Use
`LongAsMax=Yes` to retain that behavior. `ColumnSize` bounds still apply to
LONG bindings in either mode; use the ordinary variable-length SQL types with
`ColumnSize=0` for explicitly unbounded MAX parameters.

An already-executed prepared statement retains its server-side declaration
when the option changes; prepare it again to select a new declaration. DAE
parameters remain chunked in both modes.

## Data Classification

Every connection requests SQL Server Data Classification version 1, as
msodbcsql does. Set `SQL_COPT_SS_DATACLASSIFICATION_VERSION` (1400) to `2` to
also receive sensitivity ranks; values outside `1..=2` return `HY024`. The
attribute can be set while connected, and the new value is requested at the
next login. unixODBC frees the driver's connection at `SQLDisconnect` and
replays only attributes set before connecting, so there set it before
`SQLDriverConnect`.

A result set's classification is read from its IRD header (`RecNumber` 0):

- `SQL_CA_SS_DATA_CLASSIFICATION_VERSION` (1238) is the version the server
  acknowledged for the session, or `0` when it did not enable the feature.
- `SQL_CA_SS_DATA_CLASSIFICATION` (1237) is the DATACLASSIFICATION token
  payload in the [MS-TDS] layout, byte-identical to msodbcsql's for
  well-formed names shorter than 128 UTF-16 units. A 128-unit name, the
  longest SQL Server accepts, is returned where msodbcsql 18.07.0001 times
  out, and an unpaired UTF-16 surrogate is returned as U+FFFD (see
  [parity deviation 42](parity-deviations.md)). A block cursor
  (`SQL_ATTR_ROW_ARRAY_SIZE` above 1) also reports it, where msodbcsql's
  server cursor reports none (same entry). A short
  buffer receives a prefix with `01004` (msodbcsql reports `HY004`; see
  [parity deviation 41](parity-deviations.md)), and a result set
  without classification returns `HY091`.

`SQLColAttribute` does not answer either field. Each result set reports only
its own classification: as in msodbcsql, it is dropped when a statement is
prepared, when the request that runs a statement is sent to the server
(whether it then succeeds or fails), when a row read is cancelled, at the end
of the batch, and when a statement that is not prepared is closed, cancelled,
or swept by `SQLEndTran`. Ending a started transaction, with `SQLEndTran` or
by turning autocommit back on, also drops it from a prepared statement whose
cursor was already closed or has no rows left to read: after `SQL_NO_DATA`, or
on an empty result. A call that sends nothing
keeps it, as in msodbcsql, so `SQL_ERROR` alone does not mean it was cleared:
a parameter that fails conversion (`22018`), a connection busy with another
statement's results, a dead connection that session recovery cannot
reconnect, a parameter array whose every set is ignored or
fails conversion, and a data-at-execution `SQLExecute` or `SQLExecDirect`
before its last `SQLParamData` (including one cancelled at `SQL_NEED_DATA` or
between parameters). A server error that a fetch reports after rows were
delivered also keeps it. Closing the statement afterwards follows the rules
above.

## Integer connection-attribute getters

Supported integer getters accept NULL value and length pointers independently.
Successful getters report a four-byte value length when requested, except
`SQL_COPT_SS_WARN_ON_CP_ERROR`, which writes the length only when the value
pointer is non-NULL.

## Chunked SQLGetData output

When the requested representation matches the wire bytes, `SQLGetData`
streams PLP data directly into the application buffer. A short read leaves
bytes after the character terminator (or after the binary payload) untouched.
Use the indicator and return code to determine the amount returned, not the
contents of unused buffer space.

## Character encoding

Narrow character results (`SQL_C_CHAR`) use the platform client encoding:
the Windows ANSI code page (`GetACP()`), or the supported process-locale
encoding on Linux/macOS, with UTF-8 as the fallback for the C/POSIX or an
unrecognized locale. Locale selection is captured on first use; set the locale
before loading/using the driver. Changing a database collation does not select
the client's encoding.

This applies to `SQLGetData`, bound-column fetches, and procedure output
parameters, including streamed character values. Characters that cannot be
represented use the platform's best-fit/substitution behavior. Set
`SQL_COPT_SS_WARN_ON_CP_ERROR` to `SQL_WARN_YES` to include `01000` when
retrieval truncates and conversion reports loss. Like msodbcsql, a converted
result that fits returns success without a loss warning, even with this
option enabled; do not use the option as a guarantee of lossless retrieval.
Loss warnings describe only the bytes delivered by that call. On Unix,
successful iconv substitutions/transliterations do not produce loss warnings;
explicit conversion-error recovery remains distinct, matching the native
driver. Malformed source text is not a successful client substitution.

Use `SQL_C_WCHAR` for lossless Unicode retrieval; it remains UTF-16LE.
`SQL_C_BINARY` continues to return unconverted wire bytes. mssql-python's
default wide-character fetching is unchanged; an explicitly selected narrow
decoder must match the platform client encoding.

On Windows, a streamed `varchar(max)` value whose collation code page is 1252
is delivered to `SQL_C_CHAR` under ANSI code page 1252 without decoding and
re-encoding, as msodbcsql does when the code pages match. The bytes are the
same as converting them, and the copy may read ahead up to 64 KiB of the value.

**Migration note:** narrow results were previously always UTF-8. Applications
that assumed UTF-8 on a non-UTF-8 system should use wide retrieval or decode
with the client encoding. Input `SQL_C_CHAR` parameters still use UTF-8 pending
AB#47565; this change affects retrieval only.

## Exact numerics as text

A `decimal`, `numeric`, `money` or `smallmoney` value delivered as
`SQL_C_CHAR` or `SQL_C_WCHAR` to a bound column, a procedure output parameter
or `SQLGetData` (including a `sql_variant` holding one) is shortened the way
msodbcsql shortens it when the buffer is too small:

- Trailing fractional zeros are dropped, then a trailing decimal point, only as
  far as the buffer needs. If the value then fits, the call succeeds without a
  warning and the indicator reports the shortened length (`12.3400` into a
  6-byte buffer is `12.34`, length 5).
- Otherwise the value is truncated with `01004` and the full length reported.
  A `decimal` prefix never ends in a decimal point; `money` may (`12.`).
- If the integer digits cannot fit, the conversion fails with `22003` and the
  buffer is not written (msodbcsql writes the digits that fit). Bound columns
  and `SQLGetData` also leave the length untouched, where msodbcsql writes 0;
  a procedure output parameter's indicator is set to 0, as in msodbcsql
  (`SQLBindParameter`'s shared length/indicator; an octet-length pointer bound
  separately through the APD stays untouched; see
  [parity deviation 58](parity-deviations.md)).
  For a `decimal`, that is when no fractional digit
  remains to cut; for `money`, when the digits before the point do not fit.
  A buffer of one character or less is always `22003`.
- A value below one in a 2-character buffer (3 when negative) is delivered as
  `0`.

`tinyint`, `smallint`, `int`, `bigint` and `bit` have no fraction to give up:
the value fits whole or the conversion fails with `22003`, on both targets.
`real` and `float` keep plain `01004` truncation; their text differs from
msodbcsql's before any truncation (AB#52369).

`SQL_C_WCHAR` applies the same rules in UTF-16 units, with the indicator in
bytes. One difference from msodbcsql is deliberate: a `decimal` or `numeric`
whose integer digits do not fit a `SQL_C_WCHAR` buffer reports `22003` here,
where msodbcsql returns `SQL_SUCCESS` with the digits cut off (see
[parity deviation 58](parity-deviations.md)).

`SQLGetData` applies these rules to the first call on the column, where a
non-null buffer of `BufferLength` 0 is `22003` like any buffer too small for
one character. It does not return these values in parts, as msodbcsql does
not. After a `01004`, nothing of the value is left: the next call on the column
returns `SQL_SUCCESS` with length 0 (an empty string for a character target,
nothing for another type), and the call after that `SQL_NO_DATA`. Two
follow-ups leave the column in that state instead: a character call with no
room for the terminator (`BufferLength` 0), which returns `01004` with length
0, and a C type the number cannot convert to, which returns `07006`. Reading
the value again in a larger buffer therefore needs the row again, so size the
buffer from the column's display size (at most 40 characters plus the
terminator). After a `22003` the column is consumed and the next call returns
`SQL_NO_DATA`. On a column already read, msodbcsql first rejects a C type the
value cannot convert to with `07006`, where this driver returns `SQL_NO_DATA`
([AB#52427](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/52427)).
A first call with `SQL_C_DEFAULT` that truncates is also
followed by an empty success here, where msodbcsql returns `SQL_NO_DATA` at
once ([parity deviation 59](parity-deviations.md)). A null `TargetValuePtr`
(which the Windows Driver Manager rejects with `HY009`) on the first call
reports the full length and consumes the column; on a follow-up after a
`01004` it reports length 0 like any other follow-up.

A narrow client code page that does not encode digits as ASCII, such as
UTF-32LE, keeps the general character conversion for all of these APIs: plain
`01004` truncation of the whole text, and through `SQLGetData` the next call
returns the rest of the text. msodbcsql has no such client encoding to compare
with.

## Temporal character literals

Character parameters and character-column fetches accept `YYYY/MM/DD` dates
and ODBC temporal literals: `{d 'YYYY-MM-DD'}`, `{t 'HH:MM:SS'}`, and
`{ts 'YYYY-MM-DD HH:MM:SS[.fraction]'}`. Escape keywords are case-insensitive;
numeric fields are fixed-width, and timestamps retain up to nine fractional
digits before target-specific conversion. Slash dates are date-only and do
not apply inside escapes. Malformed values report `22018`.

Existing plain-text forms remain supported, including ISO `T` separators,
unpadded month/day/time fields, and times without seconds. See
[the parameter conversion notes](parameters_plan.md#character-c-type-to-a-temporal-parametertype-ab47851)
for grammar and reference-driver measurements.

## Fetch buffering

`SQL_ATTR_MAX_LENGTH` limits the bytes SQL Server sends for large character
and binary values, before conversion to the requested C type. Zero (the
default) means unlimited; nonzero values outside 8000–2147483647 are clamped
with `01S02`. On a connection handle, the setter updates existing statements
and the default for new ones. Before execution, the driver sends `SET TEXTSIZE`
only if the executing statement's limit differs from the last one it applied.
Reaching that server limit does not post `01004`; truncating the resulting
value to fit an application buffer still does. XML is not limited by TEXTSIZE.

Fetch reuses binding storage between calls while honoring descriptor changes on
the next fetch. The connection retains one heap-allocated protocol client to
avoid large client copies during result retrieval; cancellation and connection
ownership behavior are unchanged.

Maintainer-level data-path contracts are in the
[ODBC driver engineering guidelines](../../.github/instructions/mssql-odbc.instructions.md#11-performance-and-ffi-data-movement).
Measurements and trade-offs live beside the implementing code; subsystem design
notes are in this directory.

## Tracing

Tracing is disabled by default and is intended for diagnostics.

| Variable | Default | Purpose |
|---|---|---|
| `MSSQL_TDS_TRACE` | `false` | Set to `true` to enable tracing |
| `MSSQL_TDS_TRACE_LEVEL` | `warn` | Set a `tracing_subscriber::EnvFilter` expression |
| `MSSQL_TDS_TRACE_DIR` | unset | Write per-process trace files to this directory instead of stderr |
| `MSSQL_TDS_TRACE_MAX_FILE_SIZE_MB` | `100` | Roll over to a new file once the live file reaches this size. Accepts 1-1024; any other value falls back to the default. A threshold, not a hard cap - see below |

For example, from the repository root:

```bash
MSSQL_TDS_TRACE=true \
MSSQL_TDS_TRACE_LEVEL="warn,mssqlodbc=debug" \
MSSQL_TDS_TRACE_DIR="./traces" \
cargo nextest run -p mssqlodbc --lib
```

Trace events can contain SQL text and parameter values. On Unix the driver
creates trace files with mode `0600`, and warns on stderr when
`MSSQL_TDS_TRACE_DIR` is writable by group or other users, or points inside the
system temporary directory. Configuration is captured on the first ODBC call: a
relative directory is resolved to an absolute path at that point, and the
settings cannot be changed while the driver stays loaded.

Calls made on a thread whose thread-local storage has already been destroyed
behave normally but may emit no trace events. This includes calls from
`atexit` handlers and C++ static destructors on glibc-based Linux and macOS,
where `exit` destroys the calling thread's thread-locals first. A trace can
therefore end before the application's final `SQLFreeHandle` calls.

Freeing a statement there returns `SQL_ERROR`, with or without tracing, when
the free must talk to the server: its result has not been fully read, or it was
prepared and executed, so the free releases the server's prepared statement.
That needs the driver's async runtime, whose per-thread context is already
destroyed, and the runtime prints a panic message to stderr. Nothing aborts,
and `SQLDisconnect` and the DBC and ENV frees that follow succeed. Free
statement handles before exit to avoid it; closing the cursor is not enough for
a prepared statement. AB#52257 tracks making this free succeed.

### Correlation

Connection-scoped events include `dbc` (process-local connection handle ID) and
`cid` (the full physical client connection GUID). Statement calls also include
`stmt`; command execution and subsequent fetch/result calls include `exec`.
For example:

```text
2026-10-09T17:24:01.108Z, 19, ERROR, mssqlodbc::api::exec_direct, dbc=17 cid=8A73124F-61D2-4B8E-9A37-2C095D8146AB stmt=42 exec=8 SQLExecDirectW: execution failed
```

Filter by `cid` to find the connection directly, or by `dbc`, `stmt`, and `exec`
to isolate an execution. The field after the timestamp numbers the calling
thread within the process. Local IDs are scoped to one driver load/process; retain
the process-identifying filenames when combining captures. A reconnect changes
`cid` but retains `dbc`. Pool reset without reconnect retains `cid`. Startup,
environment-wide calls, invalid handles, and connection attempts before PRELOGIN
have `cid=-`. Authentication workers retain the identity of the attempt that
started them, even if a timeout lets a later attempt begin.
MultiSubnetFailover connection tasks carry context during each future poll;
TCP attempts, including retries, redirects, and recovery, have `cid=-` until
PRELOGIN supplies a GUID. The connection-ID getter retains the last established
GUID until recovery succeeds. `SQLDescribeParam`
metadata RPCs have their own execution sequence; cached descriptions do not
replace the active result's sequence.
Only result/stream continuation and cleanup APIs inherit the last accepted
execution's `exec`; this includes `SQLRowCount` after a completed no-row command.
Preparation, binding, and statement-configuration calls omit `exec` so their
errors cannot be attributed to an earlier command.
`SQLCancel`'s entry event omits `exec` until it selects the target under the
cancellation lock. Its target/return events then identify the interrupted
operation, including cancellation before the starter publishes its token.
Successful preparation also invalidates the prior execution identity: metadata
probes for the replacement statement have no `exec` until it executes.
Diagnostic retrieval logs identify the connection and statement but omit `exec`:
a rejected concurrent call may have replaced diagnostics without replacing the
active result. Use the generating call's error/return event for its execution ID.
Unassociated background-library events have no connection context.

Applications can retrieve the same uppercase GUID string using
`SQLGetConnectAttrW(SQL_COPT_SS_CLIENT_CONNECTION_ID)`: it needs 74 bytes including
the UTF-16 terminator, and the returned length is 72 bytes. This is a string, not
a binary GUID. The attribute is read-only and requires an established connection.
The GUID matches PRELOGIN's connection ID and SQL Server Extended Events that
capture `client_connection_id`. `exec` is a local execution sequence, not a TDS
ActivityID or a server request identifier.

At `warn`, failing events carry correlation but successful command history is
not collected. Use `warn,mssqlodbc=debug` for command entry/return events; add
`mssql_tds=debug` for more protocol detail. Correlation itself adds no SQL text
or parameter values, but existing events can contain them. Full GUIDs increase
trace size and make files rotate sooner. Disabled tracing skips correlation
lookup, formatting, and statement trace allocation; enabled API calls look up
handle identity once, and event formatting takes no handle locks.

### File rollover

Writing starts in `mssql_tds_trace_<timestamp>_<pid>.log`. Each rollover creates
the next numbered file (`.1.log`, `.2.log`, ...) and continues there, so the
highest-numbered file is the live one and earlier files are left untouched. A
process that never reaches the size limit leaves a single unsuffixed file. The
driver never deletes a trace file, so an enabled `MSSQL_TDS_TRACE_DIR` grows
without bound - reclaiming disk space is the operator's responsibility.

`MSSQL_TDS_TRACE_MAX_FILE_SIZE_MB` is a rollover threshold rather than a hard
cap, and an individual file can exceed it in two ways. The size is checked
between events, so the event that crosses the threshold is written whole instead
of being split across two files. And if creating the successor fails - a full or
read-only volume, for example - the driver reports the error on stderr and keeps
writing to the current file, retrying only after another size interval has been
written; while rollover is failing, the per-file limit is not enforced.
