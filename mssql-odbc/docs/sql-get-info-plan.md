# SQLGetInfoW support

## Scope and work items

This document records the complete `SQLGetInfoW` surface in mssql-odbc: what is
implemented, what intentionally differs from msodbcsql, what remains, and how
the behavior is tested. The owning user story is
[AB#46381](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/46381),
**mssql-odbc | Driver info**.

| Work item | State | SQLGetInfo scope |
|---|---|---|
| [AB#47086](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/47086) | Closed | First-release support for the 21 information types then blocking mssql-python. |
| [AB#48149](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/48149) | Active | 61 mssql-python payload names representing 59 distinct information IDs. `SQL_OWNER_USAGE` aliases `SQL_SCHEMA_USAGE`; `SQL_QUALIFIER_USAGE` aliases `SQL_CATALOG_USAGE`. |
| [AB#47996](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/47996) | Active | The remaining ODBC 3.x public information types: 25 conversion masks, the supported-SQL / SQL-92 / driver capability masks, the SQL limits, `SQL_COLLATION_SEQ`, and the deprecated `SQL_LOCK_TYPES` / `SQL_POS_OPERATIONS`. |
| [AB#49637](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/49637) | New | Report the single concurrent activity accurately; retain and document unknown-length long-data support. |
| [AB#49811](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/49811) | Active | Answer the deprecated `SQL_ODBC_SAG_CLI_CONFORMANCE` (12) and cross-check msodbcsql's table for other identifiers it answers that this driver rejects. |
| [AB#49810](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/49810) | Active | Make `SQL_GETDATA_EXTENSIONS` truthful and record each bit that differs from msodbcsql. See [GetData extensions](#getdata-extensions). |
| [AB#49812](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/49812) | Active | Report `SQL_IDENTIFIER_CASE` and `SQL_QUOTED_IDENTIFIER_CASE` from the database collation. See [Identifier case](#identifier-case). |

[AB#46406](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/46406),
`SQLGetTypeInfoW`, is another closed child of AB#46381. It is deliberately
outside this document because it returns a result set rather than an
`SQLGetInfoW` scalar value.

The current implementation covers the original loader and transaction
information, AB#47086, AB#48149, and the AB#47996 residual surface. Three
listed-but-unimplementable identifiers are deliberately excluded, each with a
verified reason:

- `SQL_ALTER_SCHEMA` is not a defined ODBC information type — it appears in no
  ODBC header, so there is nothing to return. It reaches the driver only as an
  out-of-range value and answers `HY096`.
- `SQL_DRIVER_AWARE_POOLING_SUPPORTED` and the five `SQL_DRIVER_H*` handle types
  are `ERROR_FLAG` in msodbcsql's `SQLGetInfoTable`; the handle types are also
  answered by the Driver Manager before the call reaches the driver. The driver
  core returns `HY096` to match. An application reaching the driver through the
  Driver Manager never sees that for the handle types because the DM answers
  them first; a consumer that loads the driver and resolves `SQLGetInfoW`
  directly (mssql-python) bypasses the DM and does observe the `HY096`.
- msodbcsql reserves 1151..1200 for driver-specific information types
  (`SQL_INFO_SS_RESERVED_FIRST`/`_LAST`, defined only in its internal
  `sqlsrv.h`). It answers just the top two, `SQL_INFO_SS_NETLIB_NAMEW` (1199)
  and `SQL_INFO_SS_NETLIB_NAMEA` (1200), which begin at the published
  `SQL_INFO_SS_FIRST`; see
  [Other SQLGetInfo differences](#other-sqlgetinfo-differences). The rest of
  the range, 1151..1198, returns `HYC00` rather than `HY096`
  (`sqlcinfo.cpp:699-709`). Measured against retail msodbcsql18 18.7.1.1
  (`SQL_DRIVER_VER=18.07.0001`): 1151..1198 answer `HYC00`; 1150 and
  1201..1300 answer `HY096`. The source returns `HY096` for the whole gap below
  the ODBC extended range, 1201 up to `SQL_INFO_EX_FIRST` (10000), from where
  the extended information types are answered again (`sqlcinfo.cpp:710-713`).
  No in-scope information type falls in 1151..1198, so this driver's `HY096`
  fallthrough stays.

AB#49811 swept identifiers 0..220, 1150..1300 and 10000..10050 through
`SQLGetInfoW` on both drivers, skipping the five handle types the Driver
Manager answers. `SQL_ODBC_SAG_CLI_CONFORMANCE` (12) was the only ODBC-defined
identifier msodbcsql answered that this driver rejected; it now answers
`SQL_OSCC_NOT_COMPLIANT`. No identifier went the other way.

## Compatibility evidence

Parity evidence has two sources:

- Classic source: `Sql/Ntdbms/sqlncli/odbc/sqlcinfo.cpp` in the msodbcsql repo.
- Runtime measurement: retail msodbcsql18 18.6.2.1,
  `SQL_DRIVER_VER=18.06.0002`, through the comparison leg of
  `tests/e2e/tests/get_info_test.cpp`.

The source and retail build disagree on two values. Runtime behavior is the
compatibility contract: `SQL_OUTER_JOINS="F"`,
and `SQL_CONCAT_NULL_BEHAVIOR=SQL_CB_NULL`. The statement, character-literal,
and binary-literal limits all track the packet size as `128 * packet_size`,
using the requested/configured packet size (from `SQLSetConnectAttr`,
`PacketSize=`, or `DEFAULT_PACKET_SIZE`) both before and after connecting —
never the TDS-negotiated value. Source reading supports this for msodbcsql:
`SQLGetConnectAttr` and `SQLGetInfo` both read the same `dwOptions` slot the
LOGIN7 request was built from (`sqlcconn.cpp:3326`, `sqlcmisc.cpp:3465`,
`sqlcinfo.cpp:1186`), and nothing in msodbcsql writes the ENVCHANGE-negotiated
size back into that slot — the negotiated value only resizes msodbcsql's
internal TDS buffer (`TdsHlp.cpp: BATCHCTX::NewPacketSize`), a detail
invisible to the ODBC API in the unencrypted case. Runtime measurement over
an *encrypted* connection contradicts that for retail msodbcsql18 18.6.2.1,
though: requesting `PacketSize=16384` reports back 16192, a smaller,
TLS-driven reduction the static source reading above didn't surface. This
driver has no such reduction (proven independent of negotiation by the
`Encrypt=no` mock-server unit test in `driver_connect.rs`), so the two
diverge whenever `PacketSize=` asks for more than an encrypted session
allows — see the divergence table below.
Retail's 524288 example is for its default 4096-byte packet; this driver's
`DEFAULT_PACKET_SIZE` is 8000, so an unconnected or default-configured handle
reports 1024000 instead — a real, unavoidable divergence whenever the
configured size differs from retail's default, tracked here rather than
silently matching retail's number.

A `0` (msodbcsql's "let the connection pick its own default" sentinel, from
either `SQLSetConnectAttr(SQL_ATTR_PACKET_SIZE, 0)` or `PacketSize=0`) is
exempt from the clamp on both the source and this driver, on both the
attribute and connection-string-keyword paths — `sqlcconn.cpp:1639-1642`
stores the keyword's value into the same `dwOptions` slot the attribute
writes, verbatim, with no clamp of its own — and both then report the same
`128 * 0 = 0` for the three limits above rather than a resolved default.
This driver matches that: `state.packet_size`/`ConnectionParams::packet_size`
stay `0` through `SQLGetConnectAttr`/`SQLGetInfo` while disconnected, and only
`ClientContext` (which cannot hold a literal `0`) resolves to its own default
at connect time.

## Active statements and long-data lengths

`SQL_ACTIVE_STATEMENTS` (the legacy name for
`SQL_MAX_CONCURRENT_ACTIVITIES`) reports `1`, not `0` ("no stated limit").
This is the number of concurrently active statements, not the number of
allocated statement handles. The connection's single wire owner prevents
another statement from executing while results remain pending.

`SQL_NEED_LONG_DATA_LEN` remains `"N"`: `SQL_DATA_AT_EXEC` supplies long
input without declaring its total byte count. Both the streamed PLP path
and deferred buffering accept it. Enforcing a positive
`SQL_LEN_DATA_AT_EXEC(n)` declaration is a separate promise and does not
make declaring a total mandatory.

**Evidence:** the classic `SQLGetInfoTable` in
`Sql/Ntdbms/sqlncli/odbc/sqlcinfo.cpp:278,388`, returned by
`ExportImp::SQLGetInfoW`, advertises `1` and `"Y"`. Windows x64 retail
18.7.1.1 (`SQL_DRIVER_VER=18.07.0001`) measured directly on an allocated,
unconnected DBC agrees. Before this correction, main `b746d40c` returned
`0` and `"N"`. Against the local SQL Server, both drivers rejected a second
statement with pending results using `HY000` and accepted it after closing
the first. Both also accepted unknown-length `SQL_LONGVARCHAR`,
`SQL_WLONGVARCHAR`, and `SQL_LONGVARBINARY` in 8192-byte chunks, returning
the expected 60000, 120000, and 60000 bytes respectively. Retail's `"Y"`
therefore does not establish a modern-server execution requirement.

Keep the truthful `"N"` rather than add a length requirement or advertise
one that the implementation does not have. AB#49637 owns this deliberate
metadata difference; the author approved retaining it on 2026-11-02.
See [parity registry entry 37](parity-deviations.md). The reference execution
path and the limits of this measurement are recorded there.

Rust's `execution_capabilities_are_reported_through_export` pins both values
and their widths before connect. E2E
`ActiveStatementsReportsSingleConcurrentActivity` asserts `1` on both legs;
`NeedLongDataLengthReflectsDriverContract` explicitly asserts Rust `"N"`
and retail `"Y"` without skipping either leg.
`UnknownLengthLongDataStreamsInChunks` round-trips all three long types on
both legs, independently of the metadata difference.

## Database read-only state

`SQL_DATA_SOURCE_READ_ONLY` is database-scoped, not a constant capability:
it returns `"Y"` for an actually read-only current database and `"N"` for
a writable one, independently of `SQL_ATTR_ACCESS_MODE`. A read-only access
hint on a writable database still reports `"N"` and does not prohibit DML.
Conversely, requesting read/write before login does not reject a read-only
database: its connected access-mode getter reports read-only and its
information value is `"Y"`.

Source reference: `sqlcinfo.cpp`, `SQLGetInfoW` / `ExecOption`'s database
read-only branch, together with `sqlcmisc.cpp`'s `IsDataBaseReadOnly`
path in the connection-attribute setter/getter. Runtime evidence for this
contract is retail **18.7.1.1**, `SQL_DRIVER_VER=18.07.0001`, against SQL
Server **16.0.4305.5**, separately from the 18.6.2.1 information-type sweep
above.

The implementation uses a scalar `CASE` over
`DATABASEPROPERTYEX(DB_NAME(), 'Updateability')`, returning `N'Y'` or `N'N'`.
This matches the measured API results, not a claim of byte-for-byte query
parity with msodbcsql. Lookup failures propagate; missing, NULL, or invalid
scalar answers explicitly return `SQL_ERROR` / `HY000`, not a writable default.

The shared database-state cache is keyed by catalog and
`database_change_count`, invalidated on catalog switches including raw `USE`,
and cleared on connect, disconnect, and reset. Idle lookups use the original
session. Cold lookups during a streaming cursor use a secondary context
without consuming or closing the original result. The access-mode regression
cases in `tests/e2e/tests/attributes_test.cpp` cover both getter orders with
an active large result, independence from the hint, and actual read-only state
across catalog switches. See the [access-mode contract](attributes_plan.md#access-mode-hint-versus-database-state)
for test names, parity invocation, and safe private-database provisioning
requirements. The existing fixed `"N"` row in `get_info_test.cpp` assumes
the suite's usual writable database; it is not the read-only-database contract.

## GetData extensions

`SQL_GETDATA_EXTENSIONS` reports `0`. Before AB#49810 it reported
`SQL_GD_ANY_COLUMN | SQL_GD_ANY_ORDER` (`0x03`), but this driver implements
neither: on a forward-only result, `SQLGetData` refuses an unbound column
before the last one read or before the last bound column with `07009`.

msodbcsql starts from `SQL_GD_BLOCK`, adds `SQL_GD_OUTPUT_PARAMS` unless the
application declared a version earlier than ODBC 3.8, and adds `SQL_GD_ANY_COLUMN`,
`SQL_GD_ANY_ORDER` and `SQL_GD_BOUND` only when the application sets
`SQL_COPT_SS_GETDATA_EXTENSIONS` (`sqlcinfo.cpp:358,784-800`). That option
defaults off (`sqlcconn.cpp:5780-5781`). Measured against retail msodbcsql18
18.7.1.1: `0x14` under ODBC 3.8 and `0x04` under ODBC 3.0.

| Bit | msodbcsql default | mssql-odbc | Status |
|---|---|---|---|
| `SQL_GD_ANY_COLUMN`, `SQL_GD_ANY_ORDER` | Off; on with option 1404 | Not implemented. Option 1404 is refused with `HYC00`. | Both drivers refuse the access with `07009` by default, so neither advertises these bits. |
| `SQL_GD_BOUND` | Off; on with option 1404 | Not implemented | Gap. `SQLGetData` on the last bound column returns `SQL_NO_DATA` here and `07009` from msodbcsql; an earlier bound column already returns `07009` from both. [AB#51614](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/51614) owns the SQLSTATE. |
| `SQL_GD_BLOCK` | On | Not implemented | Gap owned by Phase 10 (scrollable cursors and `SQLSetPos`) in `plan.md`. With a multi-row rowset this driver returns `24000`; msodbcsql returns `HY109` on a forward-only cursor (`sqlcdata.cpp:275-281`). AB#51614 owns the SQLSTATE. |
| `SQL_GD_OUTPUT_PARAMS` | On for ODBC 3.8 applications | Not implemented. Streamed output parameters are refused with `HYC00`. | Gap owned by the Phase 4 streamed-output limitation in `plan.md`. When implemented, report it only to ODBC 3.8 applications, as msodbcsql does. |

These are implementation gaps, not deliberate deviations, so
`parity-deviations.md` has no entry for them. Set a bit only in the change that
implements its behavior; `SQL_GETDATA_EXTENSIONS_SUPPORTED` in `odbc_types.rs`
names the tests that must change with it.

## Identifier case

`SQL_IDENTIFIER_CASE` and `SQL_QUOTED_IDENTIFIER_CASE` report
`SQL_IC_SENSITIVE` once the connection has reported a database collation that
compares case-sensitively, and `SQL_IC_MIXED` otherwise. Before AB#49812 both
were fixed at `SQL_IC_MIXED`, which is wrong for a `_CS_` or `_BIN2` database,
where `Orders` and `orders` are different objects.

msodbcsql sets `SERVCAP_ANSICASESENSITIVE` from every database-collation
`ENVCHANGE`, at login and on each database change, when the collation's
`fIgnoreCase` bit is clear (`sqlctokn.cpp:2994-2998`; `DWCompFlagsFromTDSCollation`
in `Sql/Common/include/tdssort.h`). It never clears the flag, and `sqlcinfo.cpp:1082-1094`
answers both information types from it. The answer is therefore sticky: after
`USE` from a case-sensitive database back to a case-insensitive one, the
connection still reports `SQL_IC_SENSITIVE` until it disconnects.

Measured with retail msodbcsql18 18.7.1.1 (`SQL_DRIVER_VER=18.07.0001`) against
SQL Server 16.0.1230.4, whose server collation is
`SQL_Latin1_General_CP1_CI_AS`:

| Connection | Both information types |
|---|---|
| Login to a `SQL_Latin1_General_CP1_CI_AS` or `Latin1_General_CI_AI` database | `SQL_IC_MIXED` |
| Login to a `Latin1_General_CS_AS`, `SQL_Latin1_General_CP1_CS_AS` or `Latin1_General_BIN2` database | `SQL_IC_SENSITIVE` |
| `USE` or `SQL_ATTR_CURRENT_CATALOG` from a case-insensitive to a case-sensitive database | `SQL_IC_SENSITIVE` |
| `USE` back to a case-insensitive database | Still `SQL_IC_SENSITIVE` |
| A result set still open after `USE` in the same batch | `SQL_IC_SENSITIVE` |
| Driver Manager pooled reuse of a connection that used a case-sensitive database | Still `SQL_IC_SENSITIVE` |

This driver was measured the same way and matches every row. The author chose
exact parity over following the current database on 2026-12-14:
`SQL_IC_SENSITIVE` is also the safe answer, because an application that
preserves identifier case works in both kinds of database.

`mssql-tds` records the flag in `NegotiatedSettings`, set from the login
collation and every collation `ENVCHANGE`. It survives a connection reset and
is carried across session recovery. The DBC records it at login and again from
each lease as it returns or parks, so `SQLGetInfo` can answer while a statement
holds the client. `SQLDisconnect` clears it. A `SQLGetInfo` call on another
thread while one call holds the client answers from the value recorded before
that call; a database change inside the call shows once the call returns or
parks the client, as for `SQL_DBMS_VER` and `SQL_COLLATION_SEQ`. The value
never moves back to `SQL_IC_MIXED`, so the answer is one the connection had
before the call ended.

The Driver Manager did not pool this driver in the local measurement, because
the DSN named the DLL by path rather than a registered driver: the second
checkout was a new physical connection. The e2e suite instead issues the reset
the Driver Manager sends on pooled reuse (`SQL_COPT_SS_RESET_CONNECTION` on
Windows, `SQL_ATTR_RESET_CONNECTION` elsewhere) and checks both drivers still
answer `SQL_IC_SENSITIVE`. Unit tests pin the two halves:
`SQL_ATTR_RESET_CONNECTION` keeps the flag on the DBC, and
`NegotiatedSettings::restore_login_defaults` keeps it on the client.

### Column case sensitivity

The same flag drives `SQL_DESC_CASE_SENSITIVE` for `char`, `varchar` and
`varchar(max)` result columns. msodbcsql overwrites the server's per-column
case bit for `SQLBIGCHAR` and `SQLBIGVARCHAR` with `SERVCAP_ANSICASESENSITIVE`
when it reads COLMETADATA (`sqlctokn.cpp:1019-1040`). `nchar`, `nvarchar`,
`text`, the legacy `SQLCHARACTER`/`SQLVARCHAR` tokens and every other type keep
the server's bit (`sqlctokn.cpp:768`). Measured with msodbcsql18 18.7.1.1:

| Connection | `varchar` `_CS_` | `nvarchar` `_CS_` | `varchar(max)` `_CI_` | `nvarchar` `_CI_` | `char` `_CS_` | `char` `_CI_` |
|---|---:|---:|---:|---:|---:|---:|
| Case-insensitive login | 0 | 1 | 0 | 0 | 0 | 0 |
| After `USE` of a case-sensitive database and back | 1 | 1 | 1 | 0 | 1 | 1 |

Before AB#49812 this driver reported the column's own bit for every type, so
it differed in the `char` and `varchar` columns of both rows. The driver now
applies the connection flag when it captures each result's metadata: after
execute, after a parameter array and on `SQLMoreResults`, so
`SQLColAttribute` reports it.
`SQLGetDescField` on the IRD still rejects `SQL_DESC_CASE_SENSITIVE` with
`HY091` for every column except native JSON; that gap predates AB#49812 and is
tracked by [AB#52302](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/52302).

## Capability ledger

Capability masks describe this driver rather than copying features that only
msodbcsql implements. These are observable implementation gaps, not permanent
policy decisions. The global deliberate-deviation list therefore does not
claim them as such.

| Information type | mssql-odbc answer | Difference and owner |
|---|---:|---|
| `SQL_ASYNC_MODE` | `SQL_AM_NONE` | msodbcsql advertises statement async. Planned Phase 15 in `plan.md`. |
| `SQL_MAX_ASYNC_CONCURRENT_STATEMENTS` | `0` | msodbcsql reports `1`; this driver has no async yet (`SQL_ASYNC_MODE = SQL_AM_NONE`), so it advertises no async statements. Becomes `1` with Phase 15. |
| `SQL_ODBC_INTERFACE_CONFORMANCE` | `0` | msodbcsql reports Level 2. The Core interface set requires `SQLGetCursorName` / `SQLSetCursorName`, which are unimplemented (and absent from `SQLGetFunctions`), so no named level is fully met; `0` rather than an overstated `SQL_OIC_CORE`. Unlike the bitmask rows above (where `0` means "no bits set" and is always well-formed), this is an enum whose `sqlext.h` values are only `1`/`2`/`3`, so `0` is outside the defined range: a consumer doing `== SQL_OIC_CORE` sees "below Core" rather than "Core minus cursor-name". Rises to Core with Phase 10 cursor-name support. |
| `SQL_DYNAMIC_CURSOR_ATTRIBUTES1/2` | `0` | Dynamic cursors are not implemented. Planned Phase 10 in `plan.md`. |
| `SQL_FORWARD_ONLY_CURSOR_ATTRIBUTES1` | `SQL_CA1_NEXT` | Only next-oriented forward fetch is implemented. Additional cursor operations belong to Phase 10. |
| `SQL_FORWARD_ONLY_CURSOR_ATTRIBUTES2` | `SQL_CA2_READ_ONLY_CONCURRENCY \| SQL_CA2_MAX_ROWS_SELECT` | Reports only implemented concurrency and `SQL_ATTR_MAX_ROWS`; the broader msodbcsql mask belongs to Phase 10. |
| `SQL_KEYSET_CURSOR_ATTRIBUTES1/2` | `0` | Keyset cursors are not implemented. Planned Phase 10. |
| `SQL_STATIC_CURSOR_ATTRIBUTES1/2` | `0` | Static cursors are not implemented. Planned Phase 10. |
| `SQL_BOOKMARK_PERSISTENCE` | `0` | Bookmark fetch and persistence are not implemented. Planned Phase 10. |
| `SQL_CURSOR_SENSITIVITY` | `SQL_UNSPECIFIED` | No sensitive cursor implementation. Planned Phase 10. |
| `SQL_SCROLL_OPTIONS` | `SQL_SO_FORWARD_ONLY` | Only forward-only cursors are implemented. Planned Phase 10. |
| `SQL_FETCH_DIRECTION` | `SQL_FD_FETCH_NEXT` | Deprecated identifier truthfully mirrors forward-only fetch support. Phase 10 owns additional directions. |
| `SQL_POSITIONED_STATEMENTS` | `0` | Positioned update/delete is not implemented. Planned Phase 10. |
| `SQL_POS_OPERATIONS` | `0` | `SQLSetPos` is not implemented, so no positioned operations are advertised. Planned Phase 10. |
| `SQL_LOCK_TYPES` | `0` | Deprecated `SQLSetPos` lock types; `SQLSetPos` is not implemented. Planned Phase 10. |
| `SQL_SCROLL_CONCURRENCY` | `SQL_SCCO_READ_ONLY` | Deprecated identifier truthfully mirrors read-only cursor support. Phase 10 owns additional modes. |
| `SQL_STATIC_SENSITIVITY` | `0` | Deprecated identifier; static cursor changes are not implemented. Planned Phase 10. |
| `SQL_GETDATA_EXTENSIONS` | `0` | msodbcsql reports `SQL_GD_BLOCK \| SQL_GD_OUTPUT_PARAMS` (`SQL_GD_BLOCK` alone for ODBC 3.0). Block cursors belong to Phase 10; streamed output parameters to Phase 4. See [GetData extensions](#getdata-extensions). |

The remaining implemented values in the AB#48149 slice match retail
msodbcsql, including both legacy aliases. `SQL_DATABASE_NAME` is dynamic and
follows the connection's current catalog after login,
`SQLSetConnectAttr(SQL_ATTR_CURRENT_CATALOG)`, and server `ENVCHANGE` tokens.

## Other SQLGetInfo differences

The E2E suite also exercises differences outside the capability table. They
remain visible here so every comparison skip or weakened parity assertion has
a durable owner:

| Information type | Difference | Owner |
|---|---|---|
| `SQL_USER_NAME` while the connection is **busy** and the cached value is not current | Both drivers report `USER_NAME()` and resolve it lazily, caching per database. They differ whenever a refresh is needed while a cursor is streaming — either because nothing has been cached yet, or because the cached entry was invalidated since (a `USE B; SELECT ...` batch applies the ENVCHANGE and then leaves a cursor open, so the entry is keyed to the previous database). msodbcsql spawns a second connection to run the lookup (`RefreshShilohUDTCache`, `sqlccmd.cpp` bug #656241) and reports the current database's principal; this driver reports what it holds — the empty string when nothing was cached, otherwise the previous database's principal — and re-resolves on the next call that finds the connection idle. Neither fails, neither disturbs the cursor, and they agree again once the refresh lands. | AB#48942 decided it; AB#47996 owns residual SQLGetInfo parity and carries the gap once this closes. Spawning an internal connection — a second login, TLS handshake and auth — is out of proportion to the gap; `WorksWithAnOpenCursorAndLeavesItUsable` pins the shared contract that the call still succeeds and leaves the cursor usable. The alias-type lookup (AB#48044) does log in separately while a cursor is open, because a column is usually first described then; `SQL_USER_NAME` stays off that path because a separate session's `USER_NAME()` need not be this session's principal (`EXECUTE AS`, application roles). |
| `SQL_ATTR_CONNECTION_TIMEOUT` coverage | Connection-scoped batches, transaction completion, pooled reset, and internal metadata lookups honor the timeout. Secondary metadata logins share its deadline (deviation 32); cancellation settlement and replacement login can add time beyond the request timeout. | AB#47996 owns residual parity; the reference timeout is `GetNetIOTimeOut` (`sqlcprot.h:1605`). See the [connection-operation timeout contract](driver-guide.md#connection-operation-timeouts); this is not an end-to-end pool-checkout deadline. |
| `SQL_PARAM_ARRAY_ROW_COUNTS` | This driver reports `SQL_PARC_NO_BATCH`; retail msodbcsql reports `SQL_PARC_BATCH`. | Execution semantics and measurement are recorded in `docs/parameters_plan.md`. |
| Invalid/reserved ID `65000` | Both driver cores return `HY096`. The Windows Driver Manager instead answers `SQL_SUCCESS` before exposing either driver's result; Unix forwards `HY096`. | Residual validation belongs to AB#47996; the Rust unit test pins the driver core and `ReservedInfoTypeFollowsDriverManagerContract` pins the public surface. |
| `SQL_INFO_SS_NETLIB_NAMEW` (1199), `SQL_INFO_SS_NETLIB_NAMEA` (1200) | msodbcsql answers the legacy network-library module name, `"DBNETLIB"` (`sqlcinfo.cpp:481-482`, the narrow variant converted to the ANSI code page at `:929`); this driver returns `HY096`. The name describes SQL Server Native Client's network library, which this driver does not have, and the narrow variant returns ANSI bytes through the wide entry point. | Found by the AB#49811 sweep and left unimplemented; AB#46381 owns the decision if a consumer needs it. |
| `SQL_QUOTED_IDENTIFIER_CASE` with `QuotedId=No` | msodbcsql leaves the value at `0`, which is not a defined `SQL_IC_*` value, when quoted identifiers are off (`sqlcinfo.cpp:1082-1085`; measured with retail 18.7.1.1). This driver accepts `QuotedId` but ignores it and keeps `QUOTED_IDENTIFIER` on, so it reports the same value as `SQL_IDENTIFIER_CASE`, which describes the session it opened. | Follows from the unimplemented `SQL_COPT_SS_QUOTED_IDENT` / `QuotedId` support listed in [attributes_plan.md](attributes_plan.md); implementing that support must also return `0` here. Found by AB#49812. |
| `SQL_MAX_STATEMENT_LEN`, `SQL_MAX_CHAR_LITERAL_LEN`, `SQL_MAX_BINARY_LITERAL_LEN` with an explicit `PacketSize=` over an encrypted connection | Measured against retail msodbcsql18 18.6.2.1: requesting `PacketSize=16384` reports back 16192 (`SQLGetConnectAttr(SQL_ATTR_PACKET_SIZE)` and the derived `128*x` limits both reflect the reduced number), a TLS-driven reduction not visible in the static source reading above. mssql-odbc always reports the requested/configured size, never a negotiated one. | AB#47996 owns residual SQLGetInfo parity; `MaxLengthsUseTheConnectionStringPacketSize` is skipped on the msodbcsql comparison leg (`SKIP_IF_COMPARING_MSODBCSQL`) rather than asserting a value retail doesn't guarantee. |

`SQL_CURSOR_COMMIT_BEHAVIOR` predates the pipeline slices. Its deliberate
Driver Manager interaction difference is recorded in
`docs/transactions_plan.md`.

## Test inventory

Rust unit tests validate all `STATIC_INFO` table entries' uniqueness and
dispatch (each is fetched through the real `SQLGetInfoW` path and compared
against its table value), an independent ODBC-spec width list that catches an
entry using the wrong `InfoValue` variant, the two aliases, dynamic
connection state, probes, truncation, diagnostic clearing, and `HY096`. The
E2E suite is what
pins the *actual* correct value and width against msodbcsql for entries the
comparison leg covers; the Rust suite alone cannot prove a value is right,
only that the code returns whatever the table says.

The public E2E suite validates every implemented name in the two mssql-python
slices, retail parity, the truthful capability ledger, identity and catalog
changes, diagnostic clearing, and string/numeric buffer contracts. The classic
regression suite at
`testsrc/ntdbms/sqlncli/ODBC/ODBCGEN/Tests/Raidpp/Raidpp.CPP` adds four
`TCSQLGetInfo` cases:

- Variation 1: negative string `BufferLength` is `HY090` (covered by unit and E2E).
- Variation 2: bookmark fetch direction agrees with bookmark persistence
  (covered by the capability table: neither is advertised).
- Variation 3: numeric information ignores `BufferLength` (covered by E2E).
- Variation 4: short strings return `SQL_SUCCESS_WITH_INFO` and `01004`
  (covered by E2E).

Variation 3 also checks `SQL_DRIVER_HDESC`, `SQL_DRIVER_HLIB`,
`SQL_DRIVER_HENV`, `SQL_DRIVER_HDBC`, and `SQL_DRIVER_HSTMT`. The Driver Manager
answers those handle information types itself before the call reaches the
driver; the driver core returns `HY096` as a backstop
(`handle_and_pooling_info_types_return_hy096`).

`SQL_GETDATA_EXTENSIONS` is pinned at both levels. In Rust,
`getdata_extensions_advertises_no_extension` checks the value under ODBC 3.0
and 3.8, and `getdata_extensions_option_is_refused_and_leaves_the_mask_empty`
checks the option. The `getdata_extensions_*` tests in `get_data.rs` and
`streamed_output_directions_are_refused` in `bind_param.rs` each check one
missing extension's refusal and that the reported mask leaves its bit clear.
In E2E, `GetDataExtensionsLeaveTheOptInBitsClear` runs on both drivers under
ODBC 3.8 and 3.0, and `GetDataExtensionsDescribeThisDriver` pins this driver's
`0`. The five `GetDataExtensions*` cases in `get_data_test.cpp` run in every
connection mode. The any-order, any-column and earlier-bound-column cases run
on both drivers. The last-bound-column and block cases skip the msodbcsql run
until AB#51614 aligns their results.

Identifier case is pinned at each layer. In `mssql-tds`, the
`execution_context` tests cover the flag for `_CI_AS`, `_CI_AI`,
`_CI_AS_KS_WS`, `_CS_AS`, `_CS_AI`, `_BIN2` and SQL `_CS_` collations and its
stickiness, so only `fIgnoreCase` decides it, and further tests cover login
seeding, connection reset and session recovery. In the driver,
`identifier_case_follows_the_session_across_leases_and_disconnect` drives
connect, lease return, a later case-insensitive database and disconnect, and
`identifier_case_is_sensitive_while_a_case_sensitive_logins_first_lease_is_out`
logs in to a case-sensitive mock database and asks while the first lease is out.
`identifier_case_reads_the_parked_client`,
`publish_parked_lease_records_a_case_sensitive_collation` and
`reset_connection_keeps_the_case_sensitive_collation_flag` pin the remaining
paths. E2E `IdentifierCaseMatchesTheLoginDatabase` derives the expected value
from the login database's collation, so the suite also passes with a
case-sensitive `ODBC_TEST_DATABASE`. `IdentifierCaseFollowsACaseSensitiveDatabase`,
`IdentifierCaseIsSensitiveOnLoginToABinaryDatabase`,
`IdentifierCaseCountsAUseAheadOfAnOpenResult`,
`IdentifierCaseSurvivesAPooledConnectionReset` and
`VarcharColumnCaseSensitivityFollowsTheConnection` create private databases
and assert the same values on both drivers. They skip only when `CREATE
DATABASE` is denied (error 262); any other failure fails the test.

Column case sensitivity is pinned by
`only_char_and_varchar_columns_take_the_connections_case_sensitivity` for the
type rule, by
`varchar_columns_report_the_connections_case_sensitivity_after_execute_and_more_results`
against the mock server, and by
`a_parameter_arrays_varchar_column_reports_the_connections_case_sensitivity`
for the parameter-array path.
