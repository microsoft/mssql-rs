# Parity with msodbcsql

This is the registry of deliberate behavioral deviations from msodbcsql. Follow
the [ODBC engineering instructions](../../.github/instructions/mssql-odbc.instructions.md)
for the authoritative parity, evidence, and testing requirements.

## Updating this document

Entries here are **decisions**: we know what msodbcsql does, we could match it,
and we chose not to.

When a change introduces or preserves a deliberate deviation that meets the
criteria below, add or update its numbered entry in this document in the same
change. Do not leave the decision only in code comments, a pull-request
description, or a work item.

Add one only when both are true:

- **An application can tell the difference.** Rejecting something msodbcsql
   accepts always qualifies; accepting something it rejects is milder but counts.
- **The decision is bigger than one function.** It sets a rule other code has to
   follow - an encoding, a connection-string keyword, a length unit - or it
   needed sign-off that a reader must be able to find without reading code.

Two things that look like deviations but are not:

- **A gap** - something not built yet, however deliberately deferred.
   Ex: `SQLBindCol` rejects `SQL_C_DEFAULT` where msodbcsql resolves it at fetch
   time; that is a code comment plus a work item, not an entry here.
- **A difference nothing can observe**, or one that lives in a single function.
   Explain those where they happen.

Each entry gives: what msodbcsql does, with a source citation; what this driver
does instead; why; and, where applications can regress, who signed off and
when. Link a work item when one tracks follow-up work, measurements, or decision
history; a work item is not required for a settled deviation. When one exists,
keep per-build measurements there so this file does not grow every time a new
msodbcsql build is measured.

## Deliberate deviations

1. `ActiveDirectoryManagedIdentity` is accepted as an alias for managed-identity
   authentication. msodbcsql recognizes only `ActiveDirectoryMSI`
   (`Sql/Ntdbms/sqlncli/msdart/inc/dlgattr.h` → `OPTIONADMSI L"ActiveDirectoryMSI"`);
   `ActiveDirectoryManagedIdentity` does not appear anywhere in the msodbcsql source.
   Added to match MS Learn and the sibling drivers (JDBC/.NET/go-sqlcmd). Tracked in AB#46066.
2. `SQL_C_DEFAULT` resolves the wide character SQL types to `SQL_C_WCHAR`, and
   `SQL_GUID` to `SQL_C_GUID`, following the ODBC 3.x default-C-type table.
   Applies to every direction: `SQLBindParameter` resolves at bind time,
   `SQLFetchScroll` resolves a bound column per fetch from the IRD, and
   `SQLGetData` resolves per call from the same column metadata, all through the
   same `type_rules::resolve_default_c_type`.
   msodbcsql's `Sql2CDefault` reads `rgbTRANSTYPE380`
   (`Sql/Ntdbms/sqlncli/odbc/sqlcmisc.cpp`), which resolves both to `SQL_C_CHAR`
   — an ANSI-transfer default this driver has no equivalent for, since its
   `SQL_C_CHAR` is UTF-8. Resolving UTF-16 application input to a UTF-8 buffer
   type would silently corrupt data. On the fetch side the same choice avoids
   transcoding every wide column by default. Confirmed against msodbcsql18 for
   `nvarchar` (three narrow bytes, indicator 3) and `uniqueidentifier` (the
   36-character text form, indicator 36). Note this covers only those two rows:
   `SQL_SS_XML` resolves to `SQL_C_WCHAR` in *both* drivers
   (`sqlcmisc.cpp:179` and `:218`, measured as UTF-16 with indicator 30), so it
   is **not** a deviation. `DefaultCTypeWideCharParam` and
   `DefaultCTypeGuidRoundTrips` carry `SKIP_IF_COMPARING_MSODBCSQL()` for the
   two parameter-side halves. Tracked in AB#47365.
3. Input `SQL_C_CHAR` parameters remain **UTF-8** pending AB#47565,
   except native JSON (`SQL_SS_JSON`), which uses the connection's client
   encoding before transmission as UTF-8; see the
   [JSON driver guide](driver-guide.md#json-feature-negotiation).
   msodbcsql uses the client code page -
   `dwClientCodePage = SystemLocale::Singleton().AnsiCP()`
   (`odbc/sqlcprot.h:2830`), which is `GetACP()` on Windows
   (`Common/include/Localization.hpp:742`) and `nl_langinfo(CODESET)` elsewhere
   (`LocalizationImpl.hpp:386`); the parameter path reads it directly at
   `sqlcfunc.cpp:2913`. The two therefore agree under a UTF-8 locale and differ
   on a default Windows one for narrow inputs. The original rationale that
   mssql-python requires UTF-8 in both directions was incorrect: its default
   text input and fetching use `SQL_C_WCHAR`, while explicit non-UTF-8 narrow
   fetching on Windows exposes this difference.
   AB#47564 removes the retrieval deviation: columns and output parameters
   use platform client encoding, with native conversion and optional
   `SQL_COPT_SS_WARN_ON_CP_ERROR` diagnostics. `SQL_C_WCHAR` remains UTF-16LE.
4. **Narrow parameter length is measured after destination transcoding.**
   `varchar(n)` bounds bytes in the database collation, so both `SQL_C_CHAR`
   and `SQL_C_WCHAR` are converted to that encoding before the bound is
   applied. msodbcsql follows this rule for wide input, but its
   narrow-to-narrow arm can count client bytes before conversion
   (`odbc/sqlcfunc.cpp:2952`). Because this driver's `SQL_C_CHAR` is always
   UTF-8, copying that rule would reject an accented UTF-8 value that becomes
   one byte in CP1252. The driver therefore measures the actual destination
   bytes for both C types. Overflow consisting only of trailing spaces is
   trimmed; any other overflow is `22001`. Implemented by AB#47584.
5. **An integer parameter bound to a character type is length-checked.**
   msodbcsql length-checks no integer C type (`odbc/sqlcfunc.cpp:2586`, `:2854`,
   `:3165`, `:3177`); what it does instead is undefined per build. Binding
   `12345` as `SQL_C_SLONG` to a `SQL_VARCHAR` of `ColumnSize` 3: retail
   18.05.0002 returns `SQL_SUCCESS` with no diagnostic and sends `varchar(3)`
   holding `"123"`, debug 18.06.0002 aborts on
   `assert(*pstMaxLen > 0 && *pstMaxLen >= stLen)` (`odbc/sqlcmisc.cpp:7458`),
   retail 18.6.2.1 hangs in `SQLExecute`. This driver reports `22001`. The
   fallthrough at `:7459` reads as *widening* the declaration and no measured
   build does that, so do not re-derive this one from source.
   `IntegerParamTooWideForColumnSizeIs22001` and
   `NegativeSignCountsAgainstColumnSize` carry `SKIP_IF_COMPARING_MSODBCSQL()`.
   Signed off by Theekshna Kotian (product owner) on 2026-08-28. Tracked in
   AB#47369.
6. **A `SQL_C_WCHAR` buffer of nothing but blanks bound to an integer type is
   `22018`; msodbcsql answers `HY000`** (retail 18.05.0002). The only input on
   this path where the two differ - the same blanks as `SQL_C_CHAR`, a
   zero-length wide buffer, and every other invalid literal in either width
   answer `22018` on both, so `CharParamInvalidLiteralIs22018` and
   `LocaleFormattedNumbersAreRejected` run unskipped. Mechanism not established;
   only the state is evidence. Do not generalise it - `CVT_ERROR` =
   `IDS_22_005` otherwise resolves to `22018` through the `std_error` branch of
   `SQL_DIAG_SQLSTATE` (`odbc/sqlcerr.cpp:990`) and
   `cli_common/src/clntcomn.cpp:1015`, not the server-keyed table at
   `odbc/sqlcstr.cpp:136`. `BlankOnlyWideLiteralIs22018` carries
   `SKIP_IF_COMPARING_MSODBCSQL()`. Tracked in AB#47369, which is where the
   outstanding 18.6.2.1 measurements land - keep the running record there
   rather than growing this file per build.
7. **A `max`/LOB text column converted to a typed C target is refused
   above 1 MiB; msodbcsql converts a truncated prefix and warns.** Both drivers
   cap what a typed conversion may materialize - a `varchar(max)` carries up to
   2 GB and the converter needs one contiguous literal. This driver's cap is
   `PLP_TYPED_MATERIALIZE_LIMIT` (`api/fetch_scroll.rs`) at 1 MiB; past it the
   value is drained to keep the row synchronized and answered `HYC00`.
   This applies to bound fetches and `SQLGetData`; the shared limit counts
   unread source wire bytes, including both bytes of each UTF-16 code unit.
   Earlier character reads do not count against a subsequent typed
   `SQLGetData` call's cap. Decoding
   can expand that bounded input into UTF-8, but allocation never scales with
   an unbounded server value. Below the cap, this driver converts the complete
   remaining literal, not a truncated prefix.
   msodbcsql clamps to `2*CONVBUF_SIZE` (~1244 bytes, sized for the longest
   legal `double` literal) in `EstimateBytesToRead` (`odbc/sqlcdata.cpp`), then
   converts that prefix and reports `01004` rather than failing.
   **Measured on 18.06.0001**, `varchar(max)` bound to a typed target:
   `'0'`×2000 + `'1'` returns `SQL_SUCCESS_WITH_INFO` with `01004` and a value
   of **`0`** - the truncated prefix, not the `1` in the column - for both
   `SQL_C_SBIGINT` and `SQL_C_SLONG`, and the same past 1 MiB; `'x'`×5000
   returns `22018` (the parse fails before truncation is considered, so both
   drivers agree there); a short `'42'` returns `42` on both. The skipped
   case's own payload, `'1'`×1048577 into `SQL_C_SLONG`, overflows even the
   clamped prefix and returns `22003` there against this driver's `HYC00` - so
   both drivers error on it, with different states, and
   `AOversizedBoundVarcharMaxTypedConversionIsRefusedAndDrained` carries
   `SKIP_IF_COMPARING_MSODBCSQL()` on a measured divergence rather than an
   assumed one. Refusing is deliberate: `01004` is "string data, right
   truncated", which application code routinely ignores on a numeric fetch
   because scalars are not expected to be truncatable, so on the prefix-parses
   shape msodbcsql's answer is a silently wrong number. Note the cap keys on
   the column's byte count, not on whether the text parses, so any large
   `varchar(max)` bound to a typed target reaches it - schema drift, not a
   contrived input. CI compares against 18.6.2.1; this measurement is
   18.06.0001, so re-measure there before relying on the exact prefix length.
   `SQLGetData` was re-measured on Linux with **18.06.0001** for AB#47238:
   `'0'` repeated 1048576 times followed by `'1'`, as either `varchar(max)` or
   `nvarchar(max)`, returns `SQL_SUCCESS_WITH_INFO`, `01004`, integer `0`, and
   indicator `4`. This driver returns `SQL_ERROR` / `HYC00` without changing
   either output, and both can retrieve the following column. The dedicated
   `PlpTypedOversizedValueIsRefusedAndDrained` test asserts each driver's
   result. The native caller clamps fixed conversions in `GetColData`'s
   delivery implementation (`odbc/sqlcdata.h`, `IsFixedOrBinaryWithFixedServerType`
   branch) before `FetchDataWithCopy`, consistent with `EstimateBytesToRead`.
   Reusing the bound-fetch policy for `SQLGetData` was approved by David Engel
   on 2026-09-22. Tracked in AB#47767 and AB#47238.
8. **Widening a bound narrow `max` column to `SQL_C_WCHAR` truncates on a whole
   character.** A buffer with no room for the final surrogate pair ends before
   it; msodbcsql leaves the lone high surrogate in the last payload slot on this
   narrow-source widening path, though its wide-source path is surrogate-safe
   (`GetColDataSurrogateSafe`, and `TrimPartialCodePt` for partial sequences).
   This driver's existing bound `nvarchar(max)` delivery already trims to a
   character boundary, and handing back text that does not decode from one `max`
   type but not the other would be worse than the divergence.
   `ABoundUtf8VarcharMaxDoesNotSplitASurrogatePairWhenWidening` carries
   `SKIP_IF_COMPARING_MSODBCSQL()`. Tracked in AB#47767.

   The same rule applies to a bound UTF-8-collation `varchar(max)` delivered as
   `SQL_C_CHAR` with a UTF-8 client, which is verbatim on both drivers because
   the wire and client encodings match. Measured on build 173919 with a 3-byte character against an
   8-byte payload slot: msodbcsql fills all 8 and returns
   `"\xE4\xBD\xA0\xE4\xBD\xA0\xE4\xBD"`, ending mid-character, where this driver
   stops at 6. `ABoundUtf8CollationVarcharMaxTruncatesOnACharacterBoundary`
   splits per-leg on `ODBC_TEST_TARGET` rather than skipping, so the shared part
   — both truncate, report `01004`, and deliver a prefix — stays measured.

   AB#47564 extends this driver's whole-character policy to native client
   encodings for bound `SQL_C_CHAR` output from `nvarchar(max)` and JSON.
   `ABoundNvarcharMaxTruncatesOnACharacterBoundary` and
   `ABoundJsonTruncatesOnACharacterBoundary` compute the character width with
   `Utf8ToNativeClient` and compare whole-character output against the reference
   driver's byte-capacity prefix. This preserves valid client text rather than
   introducing encoding-dependent partial characters. Evidence is limited to
   the existing UTF-8 measurement above and the standard-locale comparison runs;
   it does not establish retail behavior for every supported multibyte locale.
   A non-UTF-8 multibyte-locale comparison recording `SQL_DRIVER_VER`, client
   codeset, build, bytes, and indicator is still needed. Track that measurement
   and explicit approval of the generalized deviation in AB#47564 / AB#47767;
   neither is implied by the generalized test expectation.
9. A bound `time` / `datetimeoffset` column strides by
    `sizeof(SQL_SS_TIME2_STRUCT)` (12) and
    `sizeof(SQL_SS_TIMESTAMPOFFSET_STRUCT)` (20) rather than by `BufferLength`.
    Both drivers resolve these to the same C types under ODBC 3.8
    (`rgbTRANSTYPE380`, `sqlcmisc.cpp:220-221`), but msodbcsql's `BindOffset`
    switch has no case for them and falls through to
    `default: dwOffset = lpbindinfo->cbValueMax` (`sqlcfunc.cpp:2280-2283`).
    Measured: a two-row rowset bound `SQL_C_DEFAULT` with `BufferLength` 40 puts
    msodbcsql's second row at byte offset 40, where this driver puts it at 12;
    the indicator is 12 in both, so only the stride differs. This is the safer
    direction — msodbcsql with `BufferLength` 0 strides 0 and stacks every row in
    slot 0 — so the behaviour is kept and registered rather than matched.
    Pre-existing for an explicit `SQL_C_SS_TIME2` bind; deferred
    `SQL_C_DEFAULT` resolution makes it reachable without the application naming
    the C type.
10. A `SQL_C_DEFAULT` binding that resolves to a fixed-width C type wider than
    the application's declared `BufferLength` is left unresolved and fails the
    row (`HYC00`) rather than writing. `BufferLength` is ignored for a
    fixed-width target, which is safe when the application named that type; a
    `SQL_C_DEFAULT` binding names nothing, so honouring the C type's width would
    put 16 bytes into a 4-byte slot for a `uniqueidentifier` column, where
    msodbcsql resolves to `SQL_C_CHAR` and truncates inside `BufferLength`.
    `BufferLength` 0 is exempt — the documented idiom for a fixed-width target,
    carrying no width claim. `SQLGetData` refuses the same shape but does **not**
    carry that zero exemption, because there 0 is *also* how an application asks
    for a length without wanting a value written (the `SQL_C_BINARY` probe), so
    honouring the C type's width would put up to 20 bytes into a buffer the
    caller declared as holding none. Whether these should instead report `01004`
    with a truncated value, closer to msodbcsql, is open and untracked.
11. A zero-length `SQL_C_BINARY` `SQLGetData` on a column whose **source SQL
    type is fixed-length** reports `01004` / `SQL_SUCCESS_WITH_INFO`, where
    msodbcsql reports `22003` / `SQL_ERROR` and leaves the indicator untouched.
    The indicator carries a byte count where `binary_length` has an explicit arm
    (`int` → 4, `money` → 8, `uniqueidentifier` → 16) and `SQL_NO_TOTAL` where it
    falls through to the catch-all. That `SQL_NO_TOTAL` class is **decimal and
    numeric as well as every temporal type** (`date`, `time`, `datetime2`,
    `datetimeoffset`) — this driver has no binary encoding for any of them to
    promise a length for.
    **Source-verified.** msodbcsql selects between two policy classes on
    `IsFixedSqlType()` (`Sql/Ntdbms/sqlncli/odbc/sqlcprot.h`), which
    deliberately classifies `SQL_BINARY`, `SQL_CHAR`, `SQL_WCHAR` and every
    partial-length type (`sqlcprot.h`, `IsPartialLenType`) as *not* fixed —
    so the boundary is the **SQL** type, not the C type, and `binary(9)` sits
    on the variable side, while `decimal` / `numeric` sit on the fixed side
    (absent from both the `IsPartialLenType` case list and the
    `IsFixedSqlType` exclusion set). `ColDataRetriever<>::GetColData`
    (`odbc/sqlcdata.h`) instantiates `BinaryOutputWithFixedLengthSqlType` for a
    fixed source type, where delivery to `SQL_C_BINARY` is all-or-nothing (the
    source comments that such data "is fetched in one call"), so a short buffer
    is a data overflow rather than a truncation:
    `if (... == BinaryWithFixedLengthSqlType && (SIZE_T)cbBuf < cbDataAvail)
    { wError = IDS_22_003; }` in `InternalGetColData`, and `Error = CVT_PREC`
    (`#define CVT_PREC IDS_22_003`, `sqlcprot.h`) out of `ConvertToBinary`
    (`odbc/sqlccnvt.cpp`) on the converting route that `datetime2` takes.
    `IDS_22_003` maps to `22003` in `cli_common/src/clntcomn.cpp`. A variable
    source type instead reads `min(cbBuf, avail)` bytes and reports
    `if (!IsFixedOrBinaryWithFixedServerType() && cbDataAvail)
    wError = IDS_01_004;` with the full remaining length in the indicator.
    Line numbers are deliberately omitted: the reading is from `master`
    (`7a0c3d59`), not the 18.6.2.1 release branch, so the file + function +
    condition are the durable part of the citation.
    **Measured against 18.6.2.1** (`SQL_DRIVER_VER` `18.06.0002`) — every
    fixed-source type below answers `SQL_ERROR` / `22003` there, and `01004` /
    `SQL_SUCCESS_WITH_INFO` here, differing only in the indicator this driver
    reports:

    | column | msodbcsql | this driver |
    |---|---|---|
    | `int`, `money`, `smallmoney`, `uniqueidentifier` | `22003` | `01004`, byte count (4 / 8 / 4 / 16) |
    | `decimal(10,2)`, `decimal(38,10)`, `numeric(18,4)` | `22003` | `01004`, `SQL_NO_TOTAL` |
    | `date`, `time(7)`, `datetime2(3)`, `datetimeoffset(3)` | `22003` | `01004`, `SQL_NO_TOTAL` |
    | `binary(9)`, `varbinary(max)`, `nvarchar(10)` | `01004` + length | `01004` + length (agrees) |

    This driver does not distinguish a `sql_variant` column from the value it
    captured, and mssql-python's `sql_variant` support depends on that same
    zero-length probe succeeding (`ddbc_bindings.cpp`,
    `SQLGetData_ptr(hStmt, i, SQL_C_BINARY, NULL, 0, ...)` gated on
    `SQL_SUCCEEDED`), so matching `22003` would break every integer variant. The
    reported truncation is the important half — it is what stops a caller
    treating an undelivered value as delivered (AB#47537) — and the exact
    fixed-width SQLSTATE is left to AB#47239, which reworks binary delivery.
12. A `datetimeoffset` value converted to any target other than
   `SQL_C_SS_TIMESTAMPOFFSET` retains its written wall-clock fields after the
   offset is validated. msodbcsql instead shifts those fields into the client
   machine's local time zone through `ConvertOffsetToLocal`
   (`odbc/sqlccnvt.cpp`, defined at line 9084 and called from the conversion
   paths at lines 3926 and 4836). Matching that
   behavior would make the returned value depend on the client machine's time
   zone, so this driver deliberately ignores the offset for non-offset
   targets. `offset_is_ignored_for_non_offset_targets` pins parsed character
   input, and `DatetimeoffsetIntoSsTime2Succeeds` pins a native
   `datetimeoffset` column while skipping the msodbcsql comparison leg.

   Evidence level: source reading only. No `SQL_DRIVER_VER` or tested build is
   recorded, and unlike entry 14 nothing prevents measuring this — the
   divergence is reachable through a Driver Manager, so a
   `--compare-with-msodbcsql` case that fetches a `datetimeoffset` into a
   non-offset target on an agent whose time zone is not UTC would close it.
   That case does not exist yet: the Rust test covers only this driver, and the
   e2e case skips the reference leg. The claim predates this change — it was
   carried over verbatim from the deviation table in
   `docs/typed-columnar-fetch-plan.md`, which recorded the same behavior, the
   same citations and the same skipped leg — so promoting it into this registry
   neither introduced nor closed the gap.

   This policy applies to both bound-column and `SQLGetData` conversions.
13. A zero-length `SQL_C_BINARY` probe of a `sql_variant` wrapping an empty
   value reports `SQL_SUCCESS`, while msodbcsql reports
   `SQL_SUCCESS_WITH_INFO` / `01004`. Measured against msodbcsql
   `18.6.2.1` (`SQL_DRIVER_VER` `18.06.0002`), the build pinned by
   `msodbcsqlVersion` in
   `.pipeline/validation-pipeline.yml`. A bare empty `varbinary(8)` reports
   `SQL_SUCCESS` in both drivers. Matching the variant-only warning would
   require preserving wrapper identity after the value has been captured;
   this driver deliberately treats the captured value like its base type in
   both `SQLGetData` delivery and the subsequent
   `SQLColAttribute(SQL_CA_SS_VARIANT_TYPE)` lookup. In
   `InternalGetColData` (`odbc/sqlcdata.h`, around line 542), msodbcsql posts
   `IDS_01_004` when the output policy is binary, `cbBuf == 0`, and
   `IsVariantColumn(pColInfo)`; the warning is gated by the zero user buffer
   and variant wrapper, not by the amount of data available.
   The difference is invisible to mssql-python, whose probe is gated on
   `SQL_SUCCEEDED`. `EmptyVariantProbeConsumesValueButKeepsBaseType` accepts
   either successful return so its parity leg can still compare the base type
   and the subsequent `SQL_NO_DATA` read;
   `EmptyVariantProbeReturnsSuccessWithoutWarning` asserts each driver's exact
   return rather than skipping the reference leg, so the measurement is
   re-taken on every `--compare-with-msodbcsql` run and a future msodbcsql
   build that stops warning here fails that test instead of going unnoticed.
   Signed off by Theekshna Kotian on 2026-09-17.
14. `SQLSetEnvAttr(SQL_ATTR_ODBC_VERSION, SQL_OV_ODBC2)` is rejected with
   `SQL_ERROR` / `HY024`, and the previously selected version is left
   unchanged. msodbcsql accepts it: `SQLSetEnvAttr`
   (`odbc/sqlcmisc.cpp`, line 1021) validates only the attribute's range and
   then stores the value verbatim
   (`lpEnv->dwOptionsE[fAttribute] = (UINT_PTR)rgbValue;`), with no check on
   the version itself; `IS2xAPPE` (`odbc/sqlcprot.h`, line 1546) reads it back
   as `SQL_OV_ODBC2`, and the driver then branches on it throughout — for
   example `odbc/sqlcconn.cpp`, line 585.
   Evidence level: this rests on a source reading, not a direct-export
   measurement. `SQLSetEnvAttr` performs no validation of the value at all, so
   the reading is unambiguous, but no observed `SQL_DRIVER_VER` is recorded
   here because the claim is about the *driver's* exported entry point and the
   Driver Manager intercepts `SQL_ATTR_ODBC_VERSION` before the driver is
   loaded. `SetGetOdbcVersion2` does not close this: its own comment notes that
   no driver is loaded at that point, so it measures the DM, not msodbcsql.
   Loading msodbcsql directly and calling its exported `SQLSetEnvAttr` with
   `SQL_OV_ODBC2` would close it.
   This driver supports no ODBC 2.x application contract, so accepting the
   declaration and then behaving as 3.x would be the worse outcome: the
   application would be told its request succeeded while silently receiving
   3.x identifiers, column names, and defaults. The rule is recorded in
   §2.2 of the engineering instructions ("Do not add ODBC 2.x application
   behavior to the driver"), and removing it took version branches out of
   `catalog.rs`, `describe_param.rs`, `get_type_info.rs`, `type_rules.rs`,
   and `handles/env.rs`.
   The refusal is carried through to the connection, which is the part an
   application actually notices. The Driver Manager does **not** map a 2.x
   declaration onto 3.x on the driver's behalf — cited, not inferred: unixODBC
   replays the application's value verbatim onto the driver environment,
   passing `connection->environment->requested_version` straight into the
   driver's `SQLSetEnvAttr(SQL_ATTR_ODBC_VERSION, ...)`
   (`DriverManager/SQLConnect.c`, lines 1532-1538).
   The sequence is therefore: the DM stores `SQL_OV_ODBC2` and answers the
   application; `SQLAllocHandle(SQL_HANDLE_DBC)` also succeeds, because
   unixODBC services that call entirely inside the DM — its only gate is
   `requested_version == 0`, and no driver is consulted — so it says nothing
   about this driver. The driver is loaded at `SQLDriverConnect`, the DM
   replays the environment at `:1532`, this driver's `SQLSetEnvAttr` rejects
   `SQL_OV_ODBC2`, nothing is recorded, and the driver-side allocation at
   `:1599` reaches this driver's `SQLAllocHandle(SQL_HANDLE_DBC)`, which
   refuses with `HY010` — the SQLSTATE ODBC defines for allocating a
   connection before `SQL_ATTR_ODBC_VERSION` is set.
   What the application finally reads is Driver-Manager-specific, measured in
   build 176958: unixODBC posts its own `IM005` (`:1613-1616`), "Driver's
   SQLAllocHandle on SQL_HANDLE_DBC failed", wrapping the `HY010`; the Windows
   Driver Manager instead propagates this driver's `HY024` from the rejected
   `SQLSetEnvAttr`. Both platforms fail the connect — that part is invariant —
   so `Odbc2ApplicationIsRefused` asserts the failure plus either SQLSTATE
   rather than pinning one Driver Manager's wrapping. `HY010` remains what
   this driver posts on its own environment handle, which no Driver Manager
   application holds.
   One side effect worth knowing: unixODBC treats the rejection as evidence
   about the *driver* rather than the application — `if (ret) {
   connection->driver_version = SQL_OV_ODBC2; }`, commented "if it don't set
   then assume a 2.x driver" — so for that connection the DM classifies this
   driver as 2.x. It does not change the outcome here, since the connection is
   refused moments later, but it is the DM's reading of an `HY024` from this
   attribute.
   A 3.x application is unaffected by the gate: the env-attr replay at `:1532`
   runs before the driver-side allocation at `:1599`, so a supported version is
   always recorded first.
   Refusing beats proceeding, because proceeding would hand the application
   the 3.x contract it never asked for — `COLUMN_SIZE` where it expects
   `PRECISION`, `91`/`92`/`93` where it expects `9`/`10`/`11` — which it would
   read as its own. Failing at connect time is diagnosable; wrong metadata at
   fetch time is not.
   msodbcsql serves such an application instead: it accepts the declaration,
   and `SQLAllocConnect` asserts in debug builds only
   (`odbc/sqlcconn.cpp`, line 527) before setting the 2.x/3.5.1 flags on an
   exact match (line 587). **A real ODBC 2.x application therefore works
   against msodbcsql and cannot connect at all against this driver.** That is
   the intended consequence of not supporting ODBC 2.x, not an oversight.
   `Odbc2ApplicationIsRefused` measures both halves rather than skipping the
   reference leg: on the msodbcsql leg it asserts the connect *succeeds*, on
   the mssql-odbc leg that it is refused. The bolded claim above is therefore
   re-measured on every `--compare-with-msodbcsql` run instead of resting on a
   source reading, which is what §2.1 prefers for a test that exists solely to
   pin one registered divergence. It also doubles as the proof
   that the Driver Manager does not convert 2 to 3 — were it to convert, the
   version would arrive as `SQL_OV_ODBC3` and both legs would connect.
   `Odbc3ApplicationConnectsAndQueries` runs the identical sequence under
   `SQL_OV_ODBC3_80` to show the refusal is keyed on the declared version
   rather than the fixture, and `SetGetOdbcVersion2` covers only the Driver
   Manager's own bookkeeping, since it stops before a driver is loaded.
   One further residue: after the rejection this driver's `SQLGetEnvAttr`
   reports `0` for `SQL_ATTR_ODBC_VERSION`, where msodbcsql reports back the
   `2` it stored verbatim. Through a Driver Manager the DM answers the
   application, so this is visible only to a caller that loads the driver
   directly. Tracked in AB#48256.
   Signed off by Theekshna Kotian on 2026-09-18.
15. The TDS 8 user-agent `Driver Name` field is `MS-ODBCRS`; msodbcsql sends
   `MS-ODBC` (`tds/TdsSend.cpp`, around line 299). The classic Login7
   `ClientInterfaceName` field is not part of this deviation: this driver sends
   `ODBC` there to match msodbcsql's `pwszClientInterface` assignment in
   `odbc/sqlcconn.cpp` and the corresponding `L"ODBC"` assertion in
   `tds/TdsSend.cpp`, preserving `sys.dm_exec_sessions.client_interface_name`
   parity.

   The user-agent name intentionally distinguishes this Rust ODBC driver from
   the classic C++ driver in server-side telemetry while staying within the same
   Microsoft ODBC driver family. This mirrors the sibling binding precedent where
   Python sets a distinct user-agent driver name (`MS-PYTHON`) instead of using
   the generic TDS default. Tracked in #634.

   Evidence level: source reading only. No observed `SQL_DRIVER_VER` or tested
   msodbcsql build is recorded here because the claim is about a Login7 feature
   extension field that this driver's current parity suite can capture through
   `mssql-mock-tds`, but the comparison leg has no equivalent server-side user
   agent capture for msodbcsql. A parity measurement that connects msodbcsql
   18.6.2.1 (the build pinned in CI) to a server or proxy that records the TDS 8
   user-agent feature would close this evidence gap.
16. **Direct IPD field edits invalidate a cached plan when its SQL definition
    changes.** msodbcsql's `ParamInfoSnapshot::FHasChanged` in
    `Sql/Ntdbms/sqlncli/odbc/sqlcprot.h` is used by `SetIPDRec` in `sqlcdesc.cpp`,
    not by the direct `SQLSetDescFieldW` route. On retail 18.06.0001 through the
    Windows Driver Manager, an IPD INTEGER-to-SMALLINT field edit retained
    `sp_execute` and an INTEGER result; `SQLSetDescRec` reparsed as SMALLINT.
    This driver handles both routes consistently so the next execute reflects
    the changed SQL definition. Approved by David Engel on 2026-09-17 in the
    scope of [PR #564](https://github.com/microsoft/mssql-rs/pull/564).
    Retail 18.6.2.1 was not measured for this distinction; do not infer it from
    the driver's compatibility version string or add a parity-test skip.
17. **Special SQL types retain a conservative plan-invalidation comparison.**
    `DescRecord::parameter_definition` compares length, precision, and scale
    for types outside its named character/binary, numeric, and fixed/temporal
    arms, in addition to direction and SQL type. This differs from the
    reference-source comparison, independently of the setter-route difference
    in entry 16: at msodbcsql source `aa19092c`,
    `Sql/Ntdbms/sqlncli/odbc/sqlcdesc.cpp` maps the public SQL identifiers before
    `SetIPDRec` invokes `ParamInfoSnapshot::FHasChanged` in `sqlcprot.h`.
    `IsSQLBinary` includes mapped UDT and `IsSQLWCHAR` includes mapped XML, so
    that comparison considers only their length; mapped vector is outside all
    shape-comparison groups, so it considers only direction and SQL type.
    This driver deliberately retains the broader fallback because special
    types can encode SQL shape in these fields, such as vector dimensions and
    element type. It may re-prepare for an irrelevant field change rather
    than risk retaining an obsolete declaration. This policy is part of the
    selective design in [PR #564](https://github.com/microsoft/mssql-rs/pull/564),
    not a change to which parameter types or conversions are supported.
    `special_parameter_definitions_keep_size_precision_and_scale` pins the
    vector and UDT projections.
    The UDT projection also carries the type's catalog, schema, and name, which
    `sp_executesql` spells out in the declaration; msodbcsql's `IsSQLBinary`
    grouping compares only length, so an application that rewrites
    `SQL_CA_SS_UDT_TYPE_NAME` between executes keeps the old declaration there.
    This driver re-prepares instead, for the same reason as the rest of this
    entry. The assembly-qualified name is excluded because it never reaches the
    wire. `the_udt_name_is_part_of_the_prepared_parameter_definition` pins both
    halves.
    **Evidence limit:** this is a source comparison and a Rust unit test,
    not a measured retail reuse/re-prepare claim. The earlier 18.06.0001 RPC
    measurements did not cover these special-type edits. A supported
    Driver Manager bind/record-edit sequence with RPC capture and a recorded
    `SQL_DRIVER_VER` is still needed to establish shipping-build behavior;
    do not infer retail parity or add a comparison-test skip from this entry.
18. **`Authentication=ActiveDirectoryPassword` is refused.** msodbcsql accepts
    it: `OPTIONADPASSWORD L"ActiveDirectoryPassword"`
    (`Sql/Ntdbms/sqlncli/msdart/inc/dlgattr.h`), carried through as
    `IntegratedSecurity::ActiveDirectoryPassword` (`tds/TdsParser.h:411`) and
    dispatched by the `authMode` ternary at `tds/Parse.cpp:3661`, which selects
    `AKVCFG_AUTHMODE_PASSWORD` and feeds `AzureADAuth::GetAccessTokenW`.
    This driver parses and validates the keyword - including the rule that it
    requires both `UID` and `PWD` - and then returns `HYC00` from
    `SQLDriverConnectW`, because `configure_auth` (`src/auth/entra.rs`) has no
    arm for it and returns `UnsupportedAuth`. The refusal
    happens before any network activity.
    Excluded by design rather than deferred: the ratified authentication design
    scopes the driver to "full msodbcsql parity except AD Password" (mssql-rs
    wiki, `Design/mssql-odbc-Authentication`, commit `072f280f`). The flow sends
    plaintext credentials to Entra, supports neither MFA nor conditional access,
    is deprecated by the Microsoft identity platform, is blocked in many
    tenants, and was deprecated in SqlClient 7.0.
    **Application-visible regression:** mssql-python does not map this keyword,
    so it stays in the connection string and reaches whichever driver is
    loaded. An application using `Authentication=ActiveDirectoryPassword`
    connects today against msodbcsql; pointing that same application at this
    driver turns a working connection into `HYC00`. Signed off by Vahid
    Beiranvand on 2026-07-16 on AB#45486, which records the reconciliation with
    the auth parity review and was closed as Removed rather than implemented.
    **Evidence limit:** this is a source comparison, not a measured retail
    acceptance claim. A comparison run that records `SQL_DRIVER_VER` and the
    tested msodbcsql build while calling `SQLDriverConnectW` with
    `Authentication=ActiveDirectoryPassword` is still required to establish
    shipping-build behavior.
19. **A cross-identity orphan is released before streaming an already-live
    prepared statement, and a release error fails that execute.** The source
    reference is msodbcsql's `DropPrepHandle` (`Sql/Ntdbms/sqlncli/odbc/sqlcfunc.cpp`), which
    defers the drop in `hPrepDropDeferred`; `BuildSPPrepExec` (`odbc/sqlccmd.cpp`)
    passes that handle by reference on the next prepare, saving a round trip.
    `ProcessDAEParam` clears the deferred slot only after `SendRPCFromStmt`
    succeeds. This driver's streamed `sp_prepexec` likewise piggybacks the
    orphan and defers eviction until the complete message is sent; cancellation
    retains the orphan without assigning a new statement identity.
    The separate-release policy applies only when `begin_execute_prepared`
    reuses a live handle through `sp_execute`, whose handle parameter has no
    drop slot for another identity. It sends and drains `sp_unprepare` before
    parking that stream, analogous to the reference's forced-drop route.
    `execute.rs` propagates a release failure and restores any retained orphan.
    Do not swallow that error and continue: `StmtState::pending_unprepare`
    holds only one orphan, so returning a live prepared statement while retaining
    a separate orphan can overflow that slot at the next rebind, recreating #598.
    This is a source-verified policy difference, not a measured claim about a
    retail driver's diagnostics or wire sequence; a build-specific reference
    comparison remains outstanding. No parity test is skipped for it.
    Recorded following automated review feedback on #599 (2026-09-22);
    narrowed to the cross-identity case following review on 2026-09-24.
    Human parity sign-off has not been recorded. Tracked in #598.
20. **Catalog fallback shares the original query-timeout budget.** If a
    qualified catalog call fails with a server error, `run_catalog` retries
    unqualified across the seven implemented catalog functions. This driver
    deducts cumulative elapsed time from the original `SQL_ATTR_QUERY_TIMEOUT`
    before that retry; an exhausted budget reports the qualified attempt's
    server error instead of attempting the fallback. Whole-second truncation
    means this is not an exact 1x wall-clock cap: a sub-second remainder can
    extend the call by less than one second. msodbcsql's `DoDD` recursively
    retries through `SQLExecDirectW` (`sqlcdd.cpp:1894`), which re-reads the
    undeducted `GetQueryTimeOut(lpstmt)` (`sqlcprot.h:1607`), predicting a
    fresh full budget and up to 2x the configured timeout. Sharing the budget
    avoids doubling an application-visible call's deadline for a fallback the
    application did not request. The local mock-server test
    `catalog_retry_budget_exhausted_reports_the_original_server_error`
    establishes this driver's behavior; the reference behavior is source-only,
    not a measured retail claim. A comparison that records `SQL_DRIVER_VER`
    and the tested msodbcsql build would close that evidence gap. Decision
    recorded in #547. Human parity sign-off has not been recorded.

    The same budget also covers the `_170`-to-`_100` missing-procedure fallback
    in `SQLColumns` and `SQLGetTypeInfo`. If server error 2812 arrives after
    earlier work exhausted the original budget, this fallback reports `HYT00`
    without sending `_100`; it does not retain the 2812 as an object-resolution
    error. `missing_procedure_fallback_does_not_restart_an_exhausted_budget`
    exercises both exported APIs after a delayed SET and delayed 2812, and
    asserts that no legacy RPC is sent. The JSON-enabled native reference
    (`feature/JsonFeature`, `f112bcf703ff64cd2e46c9bee606e50289980ea5`) re-enters
    `DoDD` (`sqlcdd.cpp:1998`) or `SQLGetTypeInfoW` (`:2409`), then
    `SQLExecDirectW` (`:1973`, `:2389`), with a fresh timeout. That timeout
    difference remains source-verified, not a live native timing measurement.
    This extends the existing budget policy rather than changing it.
21. **An oversized `sql_variant` payload with a non-zero overflow is refused by
    the driver, not the server.** `sql_variant` cannot hold a `max` type
    (server error 529), so a payload past the 8000-byte ceiling has to be
    refused somewhere. msodbcsql sends it and surfaces the server's refusal as
    `42000`; this driver declares the inner type at its non-max ceiling
    (`variant_column_size`) and refuses during parameter conversion with
    `22001`, saving the round trip.
    Scope: only a *non-zero* overflow is measured here. A payload whose bytes
    past the ceiling are all zero takes `trim_zero_overflow`, which trims and
    sends rather than refusing, and
    `a_binary_variant_payload_past_the_byte_ceiling_is_truncation` pins that
    half of this driver's behavior.
    **Evidence limit:** whether msodbcsql also trims that case is a source
    reading only - `trim_zero_overflow` mirrors `CheckTrailingZeros`
    (`sqlccnvt.cpp:8690`) - and is *not* measured. Do not infer parity for the
    zero-overflow boundary from this entry. Closing it needs a both-leg case
    binding an oversized zero-filled binary `sql_variant` with `SQL_DRIVER_VER`
    recorded; if the reference refuses it, the deviation here is wider than
    stated.
    The rule is not new to binary payloads - `variant_column_size` already
    governed the character variants - but binary `sql_variant` parameters make
    it reachable for a second family of C types, so it is recorded here rather
    than left in a code comment.
    Measured against msodbcsql 18.6.2.1 (`SQL_DRIVER_VER` `18.06.0002`) on SQL
    Server 2022, Windows Driver Manager, 2026-09-25, with a `0xAB`-filled
    payload - i.e. the non-zero overflow this entry describes.
    `BinaryVariantPayloadPastTheCeilingIsRefused` asserts both legs, so the
    reference side stays measured rather than skipped. Tracked in AB#48248.
    **Evidence limit:** only the binary leg is measured. The character leg is
    covered by unit tests and shares `variant_column_size`, but no comparison
    run records msodbcsql's SQLSTATE for an oversized character `sql_variant`;
    do not infer that half from this entry.
22. **A character the target code page cannot represent is always substituted
    with `?`; msodbcsql best-fit maps many of them.** Both drivers substitute
    rather than reject, and agree on `0x3F` for a character with no mapping at
    all. They differ on the characters Windows NLS can *transliterate*:
    msodbcsql converts through `SystemLocale::FromUtf16` →
    `WideCharToMultiByte(cp, 0, ...)` (`Common/include/LocalizationImpl.hpp:1442`),
    where `dwFlags = 0` leaves best-fit mapping on and a best-fit result does
    not even set the `lpUsedDefaultChar` loss flag. `encoding_rs` is a strict
    WHATWG encoder with no best-fit tables. Measured under
    `SQL_Latin1_General_CP1_CI_AS` — `WideCharToMultiByte` and the engine's own
    `CAST(N'…' AS varchar)` agree on every row:

    | Input | msodbcsql / engine | This driver |
    |---|---|---|
    | `Ā` U+0100, `Ć` U+0106, `ě` U+011B, `Ł` U+0141, `‐` U+2010 | `A` `C` `e` `L` `-`, no loss flag | `?` |
    | `日` U+65E5 | `?`, loss flag set | `?` |
    | `€` U+20AC (in CP1252) | `0x80` | `0x80` |

    So the deviation is confined to characters with a best-fit mapping but no
    true code-page representation — Latin Extended-A, General Punctuation.
    Polish, Czech, Croatian, Turkish and Baltic text bound to a CP1252
    `varchar` transliterates on msodbcsql and becomes `?` here.

    **Not CP1252-specific.** Measured on the DBCS and OEM code pages too:
    `WideCharToMultiByte(932, ...)` substitutes `U+0141` (`3F`, loss flag set)
    while glibc `iconv -t CP932//TRANSLIT` best-fits it to `4C`, and CP437
    best-fits it to `4C` on Windows. The table above is CP1252 because that is
    where the application impact is widest, not because the behaviour is
    confined to it.

    **Not replicated because msodbcsql has no single behaviour to replicate.**
    Its non-Windows legs take transliteration from `iconv`: `cp_iconv::g_cp_iconv`
    appends `//TRANSLIT` (`LocalizationImpl.hpp:59`), which glibc honours with
    its own table and which is compiled out entirely under musl
    (`#define TRANSLIT ""`, `:51`). `Ł` is therefore `L` on Windows, `L` from a
    possibly different table on glibc, and `?` on musl — one driver, one
    version. Matching the Windows column would mean shipping and maintaining
    per-code-page best-fit tables in `mssql-tds` (`encoding_rs` will not supply
    them; `WideCharToMultiByte` is Windows-only) to chase a behaviour the
    reference driver does not hold stable across its own platforms. The `?` we
    emit is the musl leg's answer and the ODBC specification's substitution
    wording.

    **The same platform split decides the substitution *width* for an astral
    character.** Windows converts per UTF-16 code unit, so `U+1F600` becomes two
    `0x3F` bytes; so does the engine
    (`DATALENGTH(CAST(N'😀' AS varchar(4)))` is 2). **Measured on glibc 2.35
    (Ubuntu 22.04, the CI container's base): one byte.**
    `iconv -f UTF-16LE -t CP1252//TRANSLIT` emits a single `3f`, because
    `//TRANSLIT` makes iconv itself resolve the character and msodbcsql's own
    per-`WCHAR` `EILSEQ` loop (`Globalization.h`, `SkipSingleCh` + `AddDefault`)
    never runs.

    **musl is not measured.** `TRANSLIT` is empty there (`:51`), so iconv should
    instead return `EILSEQ` and hand the character back to that per-`WCHAR`
    loop — a different mechanism, and therefore possibly a different width. The
    claim here is deliberately limited to the leg that was measured; do not
    infer musl's byte count from this entry, and measure it before relying on
    one either way.

    This driver follows the Windows and engine answer, which is also the one
    that cannot let a `varchar(n)` accept a string those two reject, and it does
    so identically on every platform.
    `AstralUnmappableCharacterSubstitutesPerUtf16Unit` carries
    `SKIP_IF_COMPARING_MSODBCSQL()` for the glibc leg.

    Second-order consequence: under `SQL_COPT_SS_WARN_ON_CP_ERROR` (entry 23)
    we warn for a best-fit character where msodbcsql would not, since it does
    not count a best-fit result as loss.

    Distinct from the AB#47598 defect this entry is the residue of, where
    `encoding_rs`'s WHATWG *form-submission* semantics emitted a numeric
    character reference — `U+65E5` as the eight ASCII bytes `&#26085;`, markup
    stored in place of the value and one character counted as eight against the
    column — behind only a `tracing::warn!`. `BestFitMappableCharacterDeviates`
    carries `SKIP_IF_COMPARING_MSODBCSQL()` and pins the disagreement;
    `UnmappableCharacterIsSubstituted` and its siblings run unskipped on the
    rows both drivers agree on. Tracked in AB#47598.

    **Human parity sign-off has not been recorded.** This entry describes an
    application-visible regression against msodbcsql — Polish, Czech, Croatian,
    Turkish and Baltic text bound to a CP1252 `varchar` transliterates there and
    is substituted here — so the registry's "who signed off and when" applies.
    The decision is evidenced (measured three ways, with the musl leg explicitly
    unmeasured) but not approved; record the approver and date in AB#47598
    before relying on this entry as settled.

23. **`SQL_COPT_SS_WARN_ON_CP_ERROR` also reports code-page loss on input
    parameters; msodbcsql reports it only on retrieval.** msodbcsql posts
    `IDS_01_000_16` ("Warning: Code page translation caused loss of data",
    SQLSTATE `01000` via `cli_common/src/clntcomn.cpp:1183`) from exactly two
    sites, both in `odbc/sqlcdata.h`: the output-parameter arm (`:1297`) and the
    column arm (`:1310`). The input-parameter paths discard the loss flag
    outright — `Xlat(..., TOSERVER, NULL, ...)` at `odbc/sqlcmisc.cpp:7364` and
    `odbc/sqlccnvt.cpp:995`, and `FromUtf16(..., NULL)` at
    `odbc/sqlccmd.cpp:10975`. With the attribute on and an unmappable bound
    parameter, msodbcsql returns `SQL_SUCCESS` and posts nothing; this driver
    returns `SQL_SUCCESS_WITH_INFO` and posts `01000`.

    Initially applied to input parameters because retrieval was always UTF-8.
    AB#47564 adds the native retrieval behavior for columns and output
    parameters; input-parameter warnings remain an additional diagnostic rather
    than being removed as part of the fetch change. Substitution remains
    silent by default on both drivers.

    Four tests carry `SKIP_IF_COMPARING_MSODBCSQL()` for this entry:
    `UnmappableCharacterWarnsWhenAsked`,
    `DataAtExecutionUnmappableCharacterWarnsWhenAsked` and
    `DataAtExecutionTruncatedTailWarnsWhenAsked` in
    `param_char_conversions_test.cpp`, and `ArrayUnmappableCharacterWarnsWhenAsked`
    in `param_array_test.cpp`. The substitution they sit alongside is asserted
    unskipped by `UnmappableCharacterIsSubstituted` and
    `DataAtExecutionUnmappableCharacterIsSubstituted`.

    `ArrayUnmappableCharacterWarnsWhenAsked` carries a second obligation worth
    recording here: its follow-up statement, asserting plain `SQL_SUCCESS` on a
    value with nothing unmappable, is the only assertion in the suite that
    catches a missing `take_code_page_conversion_loss` in
    `finish_parameter_array` — an undrained verdict would warn again on an
    unrelated statement. Tracked in AB#47598.

    **Value validation matches, with one measured exception.** msodbcsql
    rejects anything but `SQL_WARN_NO`/`SQL_WARN_YES` with `HY024`
    (`odbc/sqlcmisc.cpp:2473`), and so does this driver. Measured on retail
    18.6.2.1: `SQLSetConnectAttr(dbc, 1243, (SQLPOINTER)7, 0)` answers `HY024`
    after connect but is **accepted silently before** connect — the
    `pAttributeValue > SQL_IS_ON` check at `odbc/dbcinfotoken.cpp:171` guards a
    path `SQLSetConnectAttr` does not reach pre-connect. This driver validates
    in both states; silently storing an out-of-range value is not behaviour
    worth reproducing.

24. **A collation naming no encoding this crate maps is given a fallback
    encoding; msodbcsql fails the conversion instead.** msodbcsql's
    `CodePageFromTDSCollation` (`cli_common/src/clntcomn.cpp:103-160`) seeds
    `*puiCodePage = CP_ACP`, takes `CP_UTF8` for a UTF8-flagged collation, the
    sort-ID table entry when `bSortid` is non-zero, and otherwise looks the LCID
    up in `x_rgLocaleMap` and then `GetLocaleInfoA`
    (`SystemLocale::Singleton().AnsiCP()` on non-Windows builds). If that leaves
    the code page at `CP_ACP` it returns `E_FAIL` (`:152-157`) — there is no
    fallback encoding anywhere in that function. This driver always produces
    bytes, and by **two different rules**:

    - `resolve_collation` (`mssql-tds/src/datatypes/sql_string.rs`) falls back
      to **Windows-1252**. This is the shared resolver: it backs
      `EncodingType::resolved_encoding`, so it covers decoding a fetched value,
      and `encode_narrow`, whose production callers are the `sql_variant`
      serializer and ODBC's data-at-execution transcoder
      (`DaeTarget::Narrow`).
    - `serialize_string`'s `VARCHAR | CHAR | TEXT` arm
      (`mssql-tds/src/datatypes/tds_value_serializer.rs`) falls back to a
      **Latin-1-like** mapping: a scalar at or below U+00FF is its own byte,
      anything above becomes `?` — one per UTF-16 unit, so a supplementary
      character becomes `??`. The same arm uses it when no collation is known
      at all.

    Both rules substitute per UTF-16 unit, so the width agrees between them and
    with deviation 22; measured, U+1F600 is `3F 3F` under either. What the two
    disagree on is U+0080: `0x80` under the Latin-1 mapping, but unmappable in
    Windows-1252, whose `0x80` is the Euro sign, so it substitutes to `?`.

    An application can tell the difference from msodbcsql in both cases — it
    stores a value where the reference driver would fail the bind — so this is
    recorded rather than left to code comments, even though neither rule is new.

    **Evidence level: source citation only; not measured.** The msodbcsql
    branch above is read from `clntcomn.cpp`, not observed on a retail build,
    so no `SQL_DRIVER_VER` is recorded. Reaching it needs a TDS collation whose
    LCID `GetLocaleInfoA` cannot give an ANSI code page for, which an ordinary
    server collation does not produce; the Driver Manager is not the obstacle.
    The measurement that would close this: bind a narrow parameter under such a
    collation against both drivers and record `SQL_DRIVER_VER` with each
    result, or exercise `CodePageFromTDSCollation` directly with a synthesised
    `TDSCOLLATION`.

    The table gap that once cut the other way is closed. Resolution now
    consults `lcid_to_code_page`, the server's own locale map, before the
    narrower `lcid_to_encoding` table, so every LCID a server collation carries
    resolves to its ANSI code page. Before AB#49106, 69 server collations
    (sort variants such as Japanese_Unicode and Chinese_PRC_Stroke, and locales
    such as Azeri_Cyrillic and Bosnian_Latin) fell through to these fallbacks
    and silently sent and decoded Windows-1252 bytes.
    `CollationSweepMatchesServerDecoding`
    (`mssql-odbc/tests/e2e/tests/client_code_page_test.cpp`) compares every
    server collation's decoding with the server's, and
    `every_locale_map_lcid_resolves_to_its_code_page`
    (`mssql-tds/src/datatypes/sql_string.rs`) pins the resolution order.

    Taken because erroring on a collation the driver merely does not map is a
    poor trade for an application that would otherwise round-trip its data
    correctly: the LCID tables are this crate's coverage limit, not a statement
    about the value. The split between the two rules is **not** itself
    deliberate design — it is two fallbacks that grew independently. AB#48437
    deliberately preserved it rather than unifying it, because changing the
    serializer arm's default to Windows-1252 is a behaviour change on a path
    that fix did not otherwise touch, and
    `an_unmapped_collation_keeps_the_latin1_fallback`
    (`mssql-tds/src/datatypes/tds_value_serializer.rs`) pins the current split,
    so a future unification is a visible, deliberate edit rather than a silent
    drift. `the_sql_variant_narrow_path_still_encodes_through_the_shared_encoder`
    (`mssql-tds/tests/test_narrow_param_encoding.rs`) pins the other side of it:
    the unmapped collation is the only probe that can still tell the two
    helpers apart, so it is what keeps the `sql_variant` route from being
    merged into the serializer arm.

    No application regresses at this entry's introduction: both rules predate
    it and AB#48437 preserved them unchanged, so no sign-off is recorded.
    Unifying the two defaults needs one. Decision history in AB#48437.

    **Scope is the shared serializer, not only parameters.**
    `TdsValueSerializer::serialize_value` is also what bulk copy
    (`mssql-tds/src/message/bulk_load.rs`, per column from
    `col_meta.collation`) and TVP rows (`mssql-tds/src/datatypes/sql_tvp.rs`,
    from `db_collation`) write through, so the fallbacks above and the
    resolution order AB#48437 corrected apply on those routes too. Both
    previously sent the LCID's single-byte encoding under a collation they had
    declared as `_UTF8` or a CP437/CP850 sort ID, storing corrupt cells rather
    than merely mis-framed ones; that is fixed. The corollary is that
    encoded-length validation now reaches them as well -- a cell that fit
    before can exceed its declared length once the encoding grows it. Bulk copy
    and TVP serialization report the typed overflow where the row is written;
    RPC parameters preflight it before the request is sent.
25. **An array size of 0 is rejected with `HY024` on three of the four
    spellings; msodbcsql accepts and stores it on all four.** msodbcsql has no
    lower-bound check anywhere: `IsSetStmtOptionValid` (`odbc/sqlcmisc.cpp`)
    bounds only the top of the range in its shared `case SQL_ROWSET_SIZE:` /
    `case SQL_ATTR_ROW_ARRAY_SIZE:` branch (`*pvParam > INT32_MAX` -> clamp plus
    `IDS_01_S02`), lists `SQL_ATTR_PARAMSET_SIZE` under
    `// Attributes with no validation`, and `SQLSetDescField`'s
    `SQL_DESC_ARRAY_SIZE` branch (`odbc/sqlcdesc.cpp`) likewise clamps only the
    upper bound. Zero is carried downstream rather than treated as an error:
    `odbc/sqlcmisc.cpp:5657` asserts
    `iRowStart <= pAPD->dwArraySize || pAPD->dwArraySize == 0`.

    This driver rejects 0 with `HY024` on `SQL_ATTR_ROW_ARRAY_SIZE`,
    `SQL_ATTR_PARAMSET_SIZE` and `SQL_DESC_ARRAY_SIZE`, leaving the previous
    value in place, because every reader of the value (`fetch_scroll`'s rowset
    loop, `stage_execution`'s batch builder) would otherwise carry a degenerate
    case whose only behaviour is to succeed doing nothing. **`SQL_ROWSET_SIZE`
    is deliberately not in that list** -- it accepts and stores 0, matching
    msodbcsql, since rejecting there would widen the divergence rather than
    close it (`rowset_size_accepts_zero_like_msodbcsql`). The upper bound is
    not part of this deviation: this driver matches msodbcsql's clamp including
    its per-attribute asymmetry, so `SQL_ATTR_PARAMSET_SIZE` stores an
    over-large request verbatim while the row-side spellings clamp with `01S02`.

    **Evidence level: measured.** `ArraySizeZeroIsRejected` and
    `OverlargeParamsetSizeIsStoredVerbatim` ran under `--compare-with-msodbcsql`
    on Windows, Linux and macOS (ADO build 180735) against retail msodbcsql
    18.6.2.1 / `SQL_DRIVER_VER` 18.06.0002, the version pinned by
    `msodbcsqlVersion` in `.pipeline/validation-pipeline.yml`. The harness does
    not call `SQLGetInfo(SQL_DRIVER_VER)`, so the per-platform string is
    attributed from that pin rather than read back per leg.

    The deviation is a property of this driver's setters and is pinned for all
    three rejecting spellings by unit tests calling them directly. Whether an
    application can *observe* it depends on the Driver Manager in front
    (instructions §2.2) and varies per spelling and platform:

    - `SQLSetDescField(apd, SQL_DESC_ARRAY_SIZE, 0)` -> `SQL_SUCCESS` on
      msodbcsql everywhere, `SQL_ERROR`/`HY024` here. The DM forwards
      descriptor-field writes unfiltered, so this is the observable form.
    - `SQLSetStmtAttr(SQL_ATTR_PARAMSET_SIZE, 0)` -> `SQL_SUCCESS` on msodbcsql
      on Linux and macOS, `SQL_ERROR` on Windows: masked by the Windows DM.
    - `SQLSetStmtAttr(SQL_ROWSET_SIZE, 0)` -> `SQL_ERROR` on **both** drivers
      everywhere; the DM rejects it itself, so this driver's acceptance of 0 is
      not application-observable and the e2e case does not assert it.
    - `SQLSetStmtAttr(SQL_ATTR_ROW_ARRAY_SIZE, 0)` and the **ARD** side of
      `SQLSetDescField` are **not yet measured on the reference leg** --
      `ArraySizeZeroIsRejected` records their return codes as test properties
      rather than asserting them, since DM filtering has proved both
      per-attribute and per-platform. Until that lands this entry claims nothing
      about the row-side statement spelling's observability; the driver-level
      rejection is pinned by `array_size_zero_leaves_the_descriptor_untouched`.
    - The `01S02` record on the upper clamp is not retrievable through the
      Windows DM on either driver, so the e2e case asserts return codes and
      read-back values only; the SQLSTATE is pinned at the driver boundary by
      `row_array_size_clamps_but_paramset_size_stores_verbatim`.

    Introduced with AB#48943, which made the descriptor header the canonical
    storage behind the two array-size attributes; the rejection itself predates
    it on all three spellings.
26. **A descriptor-header write that races an in-flight fetch or execute
    through that descriptor is refused with `HY010`; msodbcsql applies it.**
    msodbcsql has no statement-state check for these writes:
    `SQLSetDescField`'s preconditions (`odbc/sqlcdesc.cpp`) check only handle
    type, the IRD two-field whitelist, TVP nesting and `RecNumber`, then assign
    `rgfArrayStatus` / `pRowsProcessed` unconditionally. `SQLSetStmtAttr`'s
    `IsSetStmtOptionValid` (`odbc/sqlcmisc.cpp`) only range-checks these
    attributes; its one `HY010` is scoped to setting `SQL_ATTR_ASYNC_ENABLE`
    itself, so none of them is refused for statement state, async or not.

    This driver refuses, through both spellings, a write to a descriptor that a
    statement is currently fetching through (ARD or IRD,
    `STMT_STATE_FETCH_IN_PROGRESS`) or executing through (APD or IPD,
    `STMT_STATE_EXEC_STARTED`) — including a sibling statement sharing an
    explicit ARD/APD (`DescHandle::readers_through`). The driver does not hold
    the STMT lock across network I/O; fetch and execute snapshot these pointers
    and sizes, so a write mid-call would desynchronize the snapshot from the
    application's buffers. The check is advisory (instructions §7.2).

    Reachable only by a call concurrent with the fetch/execute: a
    single-threaded application cannot call during one, and the Driver Manager
    already refuses descriptor writes during a Need Data sequence
    (instructions §7.3).

    Evidence level: source reading only. No `SQL_DRIVER_VER` or tested build is
    recorded, and unlike entry 14 nothing prevents measuring this — the
    concurrent call is a second *thread*, not a Driver-Manager-blocked path, and
    ODBC's
    [multithreading contract](https://learn.microsoft.com/sql/odbc/reference/develop-app/multithreading)
    makes it a supported application path that reaches the driver normally. A
    `--compare-with-msodbcsql` case that writes the descriptor from one thread
    while another is blocked in `SQLFetch`/`SQLExecute` would close it. That
    case does not exist yet: the e2e suite does not exercise concurrent
    descriptor-header writes, and the Rust unit tests reach the refusal by
    setting `STMT_STATE_FETCH_IN_PROGRESS` / `STMT_STATE_EXEC_STARTED`
    directly rather than through a real in-flight call. Until it does, treat
    the msodbcsql half of this entry as read from source and not observed.

    The ARD/APD half predates AB#49060; AB#49060 extended it to the IRD/IPD
    status and rows-processed pointers, and to every header-alias attribute
    plus `SQL_ROWSET_SIZE`, which is ARD-resident without being an alias and
    so reaches the same `readers_through` walk through `set_desc_header`.

27. **Cancellation of a blocked `SQLMoreResults` reports `SQL_ERROR` / `HY008`
    rather than silently ending result navigation.** In the measured sequence
    (an unread large first row, `WAITFOR`, then a second result), native
    `SQLMoreResults` returns `SQL_NO_DATA` after cross-thread cancellation.
    Its synchronous path flushes the old result and reports no data when the
    batch no longer owns pending results (`Sql/Ntdbms/sqlncli/odbc/sqlcresl.cpp`,
    `ExportImp::SQLMoreResults`, the `!IsBusyWithMe` / no-results branch at
    lines 238-246); the explicit cancellation-to-`IDS_S1_008` check at lines
    170-185 is in its asynchronous branch.

    This driver preserves the explicit cancellation outcome across execute,
    fetch, GetData, and MoreResults instead of treating cancellation as normal
    exhaustion. This does not change teardown ordering: both drivers settle the
    interrupted operation before successful cross-thread SQLCancel returns, so
    immediately calling SQLFreeStmt(SQL_CLOSE) is safe.

    The same choice covers a signal that lands after the call's last read but
    before it returns. msodbcsql's `SQLCancel` sends ATTN while that call still
    holds `csStmt` (`sqlcmisc.cpp:759`), and the next call to read the batch
    reports `HY008` (`sqlccmd.cpp:11821-11826`). This driver settles the
    pending response in the call that was interrupted, so a cancellation never
    reaches a later call or a subsequent close: a call that would otherwise
    succeed reports `HY008` one call earlier, and a call that already failed
    keeps its own error. A response already fully received is left intact in
    both drivers. The look-ahead of up to one second for a procedure's tail,
    after a statement inside `EXEC` fails, opens this window reproducibly:
    both drivers' `SQLExecDirect` returns only the statement's `42000`, then
    msodbcsql's `SQLMoreResults` reports `HY008` where this driver's returns
    `SQL_NO_DATA`, and both leave the connection free. Outside that
    look-ahead the window is not reproducible from an application; that half
    is read from source and covered by Rust unit tests.

    **Evidence level: measured.** The `CancelLiveTest` MoreResults cases record
    `SQL_DRIVER_VER` and assert each driver's exact return code. Measured on
    Linux through unixODBC with `Threading=0`, native library
    `libmsodbcsql-18.6.so.1.1` / `SQL_DRIVER_VER=18.06.0001`, against SQL Server
    2025 CU9 (`17.0.5005.3`). The same sequence was also measured through
    Windows Driver Manager against native `SQL_DRIVER_VER=18.06.0001` with
    the same result. Other native builds have not been measured. The
    look-ahead case was measured on Windows msodbcsql 18.07.0001, loaded
    directly and through the Driver Manager, against SQL Server 2025
    (`17.00.4025`); `CancelDuringTheProcedureTailLookAheadAbandonsTheBatch`
    asserts each driver's sequence.

    Explicitly approved by the requester on 2026-10-07 for
    [AB#49223](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/49223):
    retain HY008, document the difference, and match native teardown ordering.
    The look-ahead case was added for
    [AB#45309](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/45309);
    maintainer sign-off is pending review.
28. **Connection-scoped trace events carry the full client connection GUID.**
    Classic ODBC's `CConnection::SendPreloginPacket`
    (`Sql/Ntdbms/sqlncli/tds/prelogin.cpp`, TRACEID branch) logs the GUID at
    PRELOGIN; its BID handle-allocation records link statements to connections.
    AB#48090 requests direct correlation rather than that two-step lookup.
    This driver adds `dbc`, `cid`, `stmt`, and `exec` context to existing events,
    including nested TDS events, without rendering arbitrary tracing-span fields.
    Environment-wide and invalid-handle events do not invent a connection ID.
    Command returns are DEBUG events so a DEBUG collection includes both ends.

    This deliberately increases enabled trace volume in exchange for
    independently useful incident lines and correlation across rotated files.
    No wire request or query is added. The full GUID is preferred to a
    collision-prone abbreviation. Approved by David Engel on 2026-10-09.
    Tracked in [AB#48090](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/48090).

    The native per-line-format comparison is source evidence, not a captured
    retail BID trace; a retail BID capture remains the measurement needed to
    confirm that half. The connection-ID attribute itself is not a deviation:
    Windows msodbcsql `SQL_DRIVER_VER=18.06.0001` (DLL file version
    `2018.0186.0001.01`), tested against SQL LocalDB 17.0.4085.5, returns an
    uppercase 36-character GUID string (72 UTF-16 bytes),
    supports a null length probe, reports `01004` on truncation, `HY092` on SET,
    and `08003` after disconnect. Its getter's `PrintGUID`/`fCopyStrToBuffer`
    branch in `odbc/sqlcmisc.cpp` is the implementation reference.
    On the same server, the Rust getter, command trace, and an Extended Events
    `sql_batch_starting` capture with the `client_connection_id` action reported
    the identical GUID; the deterministic PRELOGIN test pins the byte order
    and the connection/activity field order independently.

29. **A large XML input supplied through data-at-execution treats its
    `ColumnSize` as unlimited.** msodbcsql rejects `SQL_SS_XML` above 4,000 with
    `HY104`: `CheckSqlPrec`'s `SQL_XML_MAPPED` arm uses the
    `SQL_PREC_NCHAR` ceiling (`Sql/Ntdbms/sqlncli/odbc/sqlcdesc.cpp`), reached
    from `SQLBindParameter` through `CheckSqlPrecScale<TRUE>`. This driver keeps
    that result for materialized XML, but admits an input or input/output
    binding above the ceiling because `StrLen_or_IndPtr` is deferred input and
    need not be initialized until execution. The original `ColumnSize` remains
    in the descriptor and is revalidated against the positioned execution-time
    indicator: data-at-execution values use unlimited XML semantics, including
    when a mixed DAE sequence must collect an earlier value to preserve bind
    order. A non-DAE materialized value reports `HY104` from
    `SQLExecute`/`SQLExecDirect` rather than from `SQLBindParameter`.

    mssql-python preserves the caller's `setinputsizes((SQL_SS_XML, n, 0))`
    size when it switches values above 4,000 to data-at-execution. Rejecting
    that shape prevents the PLP streaming path from running at all, while XML
    has no bounded TDS declaration to preserve. The exception is limited to
    input and input/output bindings, and execution-time revalidation keeps
    ordinary oversized materialized values rejected. `LargeXmlStreamsThroughDataAtExecution`
    covers the consumer's binding shape and is skipped on the comparison leg
    because the reference driver rejects it. Tracked in AB#48349.

30. **A streamed XML value that already starts with a UTF-16LE byte-order mark
    keeps exactly one mark; msodbcsql sends two.** msodbcsql's
    `ConvertLongData` uses `fPrependXmlBOM` (`odbc/sqlccnvt.cpp:879-911`),
    selected by `WAITING_FOR_DATA` on the first `SQLPutData` call
    (`odbc/sqlccmd.cpp:4860-4876`), to prepend `XML_BOM_BYTES` before forwarding
    the application's bytes unchanged. It does not inspect those bytes, so an
    application-supplied `FF FE` follows the driver's `FF FE`.

    This driver buffers at most the first two XML bytes across `SQLPutData`
    calls. It emits one `FF FE` itself and suppresses the buffered bytes only
    when they are the same mark. This matches the materialized XML serializer,
    avoids a duplicate XML declaration marker, and preserves all non-BOM input.
    Wire-level tests cover an absent BOM, a BOM split across calls, and later
    chunks after BOM classification. Tracked in AB#48349.

31. **A busy connection's metadata lookups log in with the session's own
    authentication and encryption settings.** Both drivers read alias type
    names for `SQL_DESC_TYPE_NAME` and `SQL_DESC_LOCAL_TYPE_NAME` on the session
    when it is idle, and on a separate login while rows are pending
    (`RefreshShilohUDTCache`, `sqlccmd.cpp`). msodbcsql's `SpawnConnection`
    (`sqlcinfo.cpp`) builds that login from a fixed list of keywords - DSN,
    server or read-only routing target, failover partner, UID, PWD, current
    database, language, application intent, multi-subnet failover, TNIR,
    column encryption, vector support, `ConnectRetryCount=0` - and copies only
    the login timeout and `SQL_COPT_SS_INTEGRATED_SECURITY` among connection
    attributes. It carries no `Authentication` keyword, no
    `SQL_COPT_SS_ACCESS_TOKEN`, and no `Encrypt` or `TrustServerCertificate`;
    a `TrustServerCertificate=yes` in the session's DSN does not reach it
    either. An Entra- or token-authenticated session's lookup therefore logs in
    without its credentials, and against a server that forces encryption with a
    certificate the client trusts only through `TrustServerCertificate`, the
    lookup fails the certificate check; either way the column keeps its base
    type name. This driver logs in from the session's retained login context
    (`TdsClient::secondary_client_context`), with the current database and
    connection retry disabled, so the lookup succeeds wherever the session's
    own login did, for every method that signs in silently. Methods that may
    prompt (`ActiveDirectoryInteractive`, `ActiveDirectoryDeviceCodeFlow`) are
    never replayed, which leaves those sessions with msodbcsql's result rather
    than a sign-in window mid-call. Matching the reference would mean
    discarding credentials and trust settings the application supplied only to
    make the lookup fail. `SQL_USER_NAME` never takes this path (AB#48942; see
    `docs/sql-get-info-plan.md`).
    Measured with msodbcsql 18.6.2.1 (`SQL_DRIVER_VER` `18.06.0002`), SQL
    authentication, and `TrustServerCertificate=Yes` against SQL Server 2025,
    2026-10-15. On a server that does not force encryption (17.00.4025),
    msodbcsql reports the alias name through the Windows Driver Manager and
    through unixODBC on Ubuntu 22.04. On one that forces encryption with a
    self-signed certificate (17.00.4085), it reports `varchar` through both,
    with the setting in the connection string or, on Ubuntu, in the DSN, as it
    does against CI's server (`forceencryption = 1`, a certificate from a CA
    the test container does not trust; build 183236). This driver reports the
    alias name against both, so
    `AliasTypeLiveTest.NameIsReportedWhileTheCursorIsOpen` asserts only its
    leg. **Evidence limit:** the Entra and access-token sessions are a source
    reading only. The same test on an Entra-authenticated connection with
    `SQL_DRIVER_VER` recorded would close it. Tracked in AB#48044. Human parity
    sign-off has not been recorded.

    Database-updateability lookups for `SQL_ATTR_ACCESS_MODE` (get and the
    connected `READ_WRITE` setter) and `SQL_DATA_SOURCE_READ_ONLY` use the
    same secondary-login policy. Their reference path is `IsDataBaseReadOnly`
    (`sqlcmisc.cpp:1697-1716`, `3045-3058`, `8817-8845`) through `ExecOption`
    (`sqlcinfo.cpp:494-573`): a failed spawned login propagates `SQL_ERROR`
    instead of the alias-type lookup's base-name fallback. This driver
    retains authentication and trust settings, reports the database state,
    and rejects `READ_WRITE` on a read-only database with `HY024`.
    CI build 184911 measured the pinned msodbcsql 18.6.2.1 package failing
    both cold streaming getter tests in every concurrency mode and the
    read-only-database streaming case, while all Rust-driver cases passed.
    The three streaming tests in `attributes_test.cpp` therefore assert only
    the Rust leg; idle-session and raw `USE` assertions remain on both legs.
    **Evidence limit:** the CI log records the package version, not a separate
    `SQL_DRIVER_VER` measurement for these access-mode cases; their
    authentication/encryption mechanism shares the source and retail
    evidence above. Tracked in AB#49297. Human parity sign-off has not been
    recorded.

32. **`SQL_ATTR_CONNECTION_TIMEOUT` bounds a busy connection's metadata
    lookup, its login included.** msodbcsql bounds the alias-type lookup on an idle
    session with the connection timeout (`GetNetIOTimeOut`), but on a busy one
    `RefreshShilohUDTCache` (`sqlccmd.cpp`) reads the timeout of the connection
    it spawned, which `SpawnConnection` (`sqlcinfo.cpp`) never sets: the read
    is unbounded and the login has only the login timeout it copies. A
    separate login's `systypes` read waits on the session's own uncommitted
    `CREATE TYPE`, so describing a column inside that transaction blocks
    `SQLColAttribute` indefinitely. This driver applies one connection-timeout
    deadline to the login and the read; past it the column keeps its base type
    name and the next description retries. With the default timeout of 0 the
    drivers match: the read is unbounded and the login has the login timeout.
    `connection_timeout_bounds_a_secondary_login_and_its_read`
    (`alias_types.rs`) pins the bound. Measured on SQL Server 2025 (17.00.4025),
    2026-10-15: a second connection's `systypes` read blocked behind another
    session's uncommitted `CREATE TYPE` until its 3-second command timeout.
    **Evidence limit:** msodbcsql's busy-path timeout is a source reading only.
    Tracked in AB#48044. Human parity sign-off has not been recorded.

    Database-updateability lookups share this driver's deadline across the
    login and read. Unlike `RefreshShilohUDTCache`, msodbcsql's `ExecOption`
    (`sqlcinfo.cpp:504`, `548`) uses the parent's `GetNetIOTimeOut` for the
    spawned read, so only login/deadline accounting differs here: its login
    uses the copied login timeout, whereas this driver's connection timeout
    also bounds the login and the time remaining for the read. With a
    connection timeout of 0, the inherited login timeout still applies.
    `secondary_login_timeout_is_reported_and_original_session_remains_usable`
    and `secondary_read_timeout_leaves_the_original_session_untouched`
    (`database_read_only.rs`) pin error propagation without disturbing the
    original session. **Evidence limit:** the reference timeout behavior is
    source-only; no stalled retail login/read measurement is recorded for
    access mode. Tracked in AB#49297. Human parity sign-off has not been
    recorded.

33. **DNS fallback is published only by a completed, accepted login.**
    Source comparison: SNI's `GetCachedAddrInfo`
    (`Sql/Common/DK/sni/src/dns_cache.cpp`) adds every successful resolution
    before login and consults that cache when `GetAddressInfo` fails.
    `BATCHCTX::ProcessFeatureExtAck`
    (`Sql/Ntdbms/sqlncli/tds/Parse.cpp`, `FEACK_DNSCACHE` and `_EXIT`) passes its
    local `useDNScache` verdict to `SNISetInfo`; the
    `SNI_QUERY_CONN_DNSCACHE` arm in `Sql/Common/DK/sni/src/sni.cpp` deletes the
    host on a false verdict. A DNS allow parsed before another malformed
    feature remains true at that exit; no FEATUREEXTACK invokes no setter.

    This driver's shared `mssql-tds` path instead retains each resolution on
    its connection, publishing it only after LOGINACK, a successful terminal
    DONE, and a positive DNS acknowledgement in the last FEATUREEXTACK.
    A completed accepted response with a negative or missing DNS
    acknowledgement removes the host. A malformed FEATUREEXTACK also
    revokes it after that accepted response is drained, rather than keeping
    a partial allow as SNI's source does. Rejected, incomplete, and
    authentication-continuation responses cannot publish or remove an entry.
    **No FEATUREEXTACK leaves the cache unchanged**, including a routing
    response from an Azure gateway; it is not treated as a negative verdict.

    The intent is to share only server-allowed addresses and keep a transient
    rejected login from destroying the fallback needed by its next retry.
    Consequently, a resolution followed by a failed or unacknowledged first
    login cannot prime fallback as SNI's eager path can. Concurrent logins
    publish their own addresses in completed-verdict order, rather than
    keeping the most recent DNS lookup. The per-connection candidate follows
    SqlClient's `pendingSQLDNSObject` model, not SNI's eager insertion.
    Deterministic replay tests cover rejection after FEATUREEXTACK,
    continuations, truncation, malformed acknowledgements, and routing with
    no FEATUREEXTACK. Mock-server tests exercise the public connect path,
    retained fallback, explicit revocation, and MultiSubnetFailover with an
    unreachable first address.

    **Evidence limit:** these msodbcsql comparisons are source readings, not
    a retail-driver measurement. A controlled DNS-outage comparison against
    a named retail build, with `SQL_DRIVER_VER` recorded, remains necessary;
    Azure SQL Proxy/Redirect and session-recovery outage tests have not been
    run. No human parity sign-off has been recorded. Tracked in AB#49294.

34. **Eligible TCP connections default to MultiSubnetFailover (MSF) on.**
    msodbcsql's login construction in `ConnectIt`
    (`Sql/Ntdbms/sqlncli/odbc/sqlcconn.cpp`, `MultiSubnetFailover` branch)
    defaults `conninfo.fMultiSubnetFailover` to zero. Its reset path also seeds
    `SQL_COPT_SS_MULTISUBNET_FAILOVER` off. This driver instead resolves
    explicit connection > application startup default > deployment environment
    > built-in true. The ODBC attribute overrides the keyword; explicit off
    remains off. Startup defaults freeze before connection creation and are
    retained by recovery and secondary contexts. ODBC applications configure
    the default with `MSSQL_RS_MULTISUBNET_FAILOVER_DEFAULT=true|false` before
    first use; native Rust, Python, and JS also expose a startup setter.
    Separately loaded modules do not share that setter's state.

    Inherited on is suppressed for explicit non-TCP transports, DAC, a
    failover partner, and instances needing SSRP; explicitly requesting
    incompatible MSF is an error. On Windows, local targets without a protocol
    or port also suppress inherited on, preserving the shared-memory-first
    waterfall for local instances with TCP/IP disabled. Explicit MSF on,
    `tcp:`, or a port still selects TCP. Bare non-local names, and bare names
    on other platforms, select TCP when enabled. MSF off restores the waterfall
    and full sequential address walk. More than 64 addresses fails before opening
    sockets, not by racing a truncated list. The native reference's
    `Tcp::ParallelOpen` -> `SocketOpenParallel` ->
    `ParallelConnectWaitSet::Initialize` (`Sql/Common/DK/sni/src/tcp.cpp`,
    `dwAddresses > 64`) also reports `SNIE_47`; that comparison is source evidence,
    not a retail multi-address measurement.

    **Measurement:** Windows x64 retail 18.7.1.1
    (`SQL_DRIVER_VER=18.07.0001`), 2026-10-21, direct exported APIs:
    a new DBC reports MSF 0; setters 0/1 succeed and 2 returns `HY024`.
    This PR's debug DLL reports MSF 1, accepts 0/1, and returns `HY024` for 2.
    Both report a four-byte numeric length. These are disconnected-handle
    measurements: the Driver Manager caches pre-connect setters and does not
    exercise the driver's validation on a never-connected DBC. A local
    Driver Manager login to the mock did not complete, so connected keyword
    precedence and network behavior are not claimed as retail measurements.
    `MultiSubnetFailoverReportsTheEffectiveSetting` pins each driver's
    expected connected values for explicitly addressed TCP endpoints, not the
    implicit local Windows waterfall. Its connection-string/attribute matrix
    requires `ODBC_TEST_SERVER` (and an explicit port for a named instance).
    Running that suite
    against the CI-pinned retail build and SQL Server closes this evidence gap.

    The intent is one immediate parallel strategy rather than TNIR's staged
    behavior, aligned with the planned next-major Microsoft.Data.SqlClient
    direction, **not a claim about a shipped .NET default**. Existing SqlClient
    releases expose `Switch.Microsoft.Data.SqlClient.EnableMultiSubnetFailoverByDefault`
    in `LocalAppContextSwitches`; `DbConnectionStringDefaults` uses it only
    when a connection does not explicitly specify MSF.
    The author approved implementing this revised direction on 2026-10-21.
    Maintainer product/parity approval remains pending on
    [PR #746](https://github.com/microsoft/mssql-rs/pull/746). Tracked in AB#49293.

35. **TNIR is omitted; only disabled compatibility inputs are accepted.**
    msodbcsql's `ConnectIt` (`odbc/sqlcconn.cpp`, `Tnir` branch)
    defaults `conninfo.fTnir` on and accepts `Enabled`/`Disabled`.
    `ExportImp::SQLSetConnectAttrW` (`odbc/sqlcmisc.cpp`, `SQL_COPT_SS_TNIR`) accepts 0/1
    before connect and rejects larger values with `HY024`.
    `Tcp::Open` (`sni/src/tcp.cpp`) selects sequential-first or parallel
    behavior from `transparentNetworkIPResolution`.

    This driver has no TNIR algorithm or enabled state.
    `TransparentNetworkIPResolution=Disabled` and `SQL_COPT_SS_TNIR=OFF`
    succeed as no-ops; `Enabled`/`ON` returns `HYC00`, malformed keyword values
    and numeric values above 1 return `HY024`. Its getter always returns off.
    A connected setter remains `HY011`. Native Python mirrors this policy
    with exceptions. TNIR off never changes MSF: use `MultiSubnetFailover=No`
    to request sequential TCP.

    **Measurement:** the same Windows x64 retail 18.7.1.1
    (`SQL_DRIVER_VER=18.07.0001`) direct-API probe accepts TNIR 0/1, rejects 2
    with `HY024`, and reports 0 on a fresh DBC. This PR's debug DLL accepts 0,
    rejects 1 with `HYC00`, rejects 2 with `HY024`, and reports 0.
    The reference's initial getter is stored state, not proof that its
    algorithm is disabled. `TnirOffIsAcceptedAndOnIsUnsupported` compares
    attribute OFF through connect and keyword ON at the connection boundary;
    the exported-API unit test pins the attribute ON rejection. Build 184802's
    Windows ARM leg demonstrated that the Windows Driver Manager also caches
    pre-connect setters after `SQLDisconnect`, so a setter's success there
    does not measure driver validation. Connected retail comparison remains
    tracked as described in entry 34.

    This deliberate omission avoids maintaining TNIR's additional staged
    connection behavior after the senior review identified its support burden.
    Modern .NET SqlClient likewise does not implement TNIR; .NET Framework
    retains it for compatibility and deprecates it in 7.1. That is supporting
    design context, not the ODBC parity authority. The implementation decision
    was approved by the author on 2026-10-21; maintainer product/parity sign-off
    remains pending. Tracked in AB#49293.

36. **Failover-partner keywords constrain MSF on every platform, without
    implementing database mirroring.** This driver accepts `Failover_Partner`
    and `FailoverPartner` on Windows, Linux, and macOS without an unknown-keyword
    warning. A nonempty partner suppresses inherited MSF; explicit MSF on is an
    error. It does not connect to the partner, and `FailoverPartnerSPN` remains
    recognized but ignored. Database-mirroring failover is still an implementation
    gap, not a feature supplied by this keyword mapping.

    **Source-level comparison:** msodbcsql's `SQLDriverConnectW` passes
    `x_ullBitMapDriverConnectKeys` to `ParseAttrStr`
    (`Sql/Ntdbms/sqlncli/odbc/sqlcconn.cpp`). That bitmap includes
    `KEY_FAILOVERPARTNER` and `KEY_FAILOVERPARTNERSPN` only outside
    `MPLAT_UNIX` (the VSTS 831337 branch). `ParseAttrStr` requires both a lookup
    match and the bitmap bit; otherwise it ignores the value and returns
    `S_FALSE`, and the caller reports invalid-attribute information. Thus the
    Unix source does not treat a supplied partner as an MSF constraint.

    This driver deliberately retains the input as a cross-platform applicability
    constraint rather than letting default-on MSF override an application's
    declared partner configuration. `msf_getter_tracks_connected_policy_without_leaking_keywords_to_reconnects`
    exercises both spellings through a mock login and confirms MSF off for the
    connected session, without letting the keyword leak into the next login.
    **Evidence limit:** the native Unix behavior is a source reading, not a
    retail-driver measurement. A connected Linux/macOS comparison with the retail
    build and `SQL_DRIVER_VER` recorded must confirm the warning and effective
    MSF value. This does not change the separate mirroring implementation gap.
    Maintainer parity sign-off remains pending. Tracked in AB#49293.

37. **Long-data input does not require a declared total length.**
    This driver reports `SQL_NEED_LONG_DATA_LEN="N"` and accepts
    `SQL_DATA_AT_EXEC` for supported long input through both streamed PLP
    and deferred buffering. A positive `SQL_LEN_DATA_AT_EXEC(n)` still
    commits the caller to supplying exactly `n` bytes; that is not a
    requirement to declare a total.

    **Reference:** `SQLGetInfoTable` in
    `Sql/Ntdbms/sqlncli/odbc/sqlcinfo.cpp:388` advertises `"Y"`;
    `ExportImp::SQLGetInfoW` returns it as a one-character string.
    Source inspected at msodbcsql master `dc673881adda90a8c78e51ecfa1e7ec67d38ebc1`.
    In `sqlccmd.cpp`, the `SQLParamData` path maps `SQL_DATA_AT_EXEC` to
    `NO_PARAM_LENGTH` (:5429-5433). Its close-time length check only applies
    when `cbDAEDataTotal > 0` (:6010-6011). The long-data requirement in
    the `SQLSetPos` data path is guarded by `!ISYUKON` (:4156-4160), so
    that older-server branch does not justify rejecting unknown totals on
    modern parameter execution.

    **Measurement:** Windows x64 retail 18.7.1.1
    (`SQL_DRIVER_VER=18.07.0001`) reports `"Y"` on a directly allocated,
    unconnected DBC; main `b746d40c` reports `"N"`. Both drivers successfully
    execute unknown-length `SQL_LONGVARCHAR`, `SQL_WLONGVARCHAR`, and
    `SQL_LONGVARBINARY` input, supplied in 8192-byte chunks, with server
    byte lengths 60000, 120000, and 60000. This measures parameter input
    against a modern SQL Server, not legacy servers or positioned updates.
    `NeedLongDataLengthReflectsDriverContract` measures each driver's
    advertised value on the e2e comparison legs;
    `UnknownLengthLongDataStreamsInChunks` pins the shared input capability.

    Reporting `"N"` preserves the implemented unknown-total contract instead
    of making applications precompute a length unnecessarily. The decision
    spans SQLGetInfo and DAE execution, so it belongs in this registry.
    The author approved retaining `"N"` on 2026-11-02; maintainer parity
    sign-off remains pending. Owned by AB#49637, with the
    [SQLGetInfo plan](sql-get-info-plan.md#active-statements-and-long-data-lengths).

38. **A busy-rejected isolation change retains the last applied getter value.**
    Both isolation attributes return `SQL_ERROR` / `HY000` without applying
    the requested level or discarding application results. After that failure,
    msodbcsql reports the rejected requested level through both
    `SQL_ATTR_TXN_ISOLATION` and `SQL_COPT_SS_TXN_ISOLATION`; this driver
    continues reporting the last successfully applied attribute value.

    **Reference:** `ExportImp::SQLSetConnectAttrW` in
    `Sql/Ntdbms/sqlncli/odbc/sqlcmisc.cpp` normalizes the vendor alias
    (:1755-1758), transfers an `ExecImmediate` failure without leaving the
    switch (:1812-1828), then stores `vParam` unconditionally (:2940-2942).
    `ExportImp::SQLGetConnectAttrW` reads that option slot (:3466-3469).
    Source inspected at master `dc673881adda90a8c78e51ecfa1e7ec67d38ebc1`.

    **Measurement:** Windows x64 retail DLL `2018.0187.0001.01`,
    `SQL_DRIVER_VER=18.07.0001`, through Windows Driver Manager on 2026-11-02.
    With READ COMMITTED initially selected, requesting SERIALIZABLE with
    unread rows or an exhausted first result followed by a pending second
    result returns `HY000`; both getters then report SERIALIZABLE. Closing
    the cursor reveals that the server remains READ COMMITTED. Both setter
    aliases were measured. `IsolationGetterAfterBusyRejection` pins each
    driver's getter values, unchanged server level, and successful retry,
    recording the tested driver's version on each comparison leg.

    Retaining the applied value keeps getter state consistent with a failed
    setter and prevents the existing same-value shortcut from suppressing a
    close-and-retry's SET. That shortcut remains a separate implementation
    gap tracked in [#798](https://github.com/microsoft/mssql-rs/issues/798);
    this entry does not settle its eventual replacement. No runtime behavior
    changes here; maintainer parity sign-off remains pending on
    [PR #770](https://github.com/microsoft/mssql-rs/pull/770).

39. **Finite packet sends are bounded, and language batches and transaction
    requests share send time with their response budget.** In the reference
    source, `ExecImmediate` and `ExecTMRImmediate`
    (`Sql/Ntdbms/sqlncli/odbc/sqlccmd.cpp`, synchronous send/response branches)
    pass the same `TimeOut` to `SendSQLFromStmt`/`SendTMRequest` and then
    `ProcessTDSStream`, without deducting send elapsed time. `SendPacket`
    (`Sql/Ntdbms/sqlncli/tds/TdsSend.cpp:1220`) calls
    `SNIWrite(packet, length)` without an explicit request-deadline argument.
    That call signature alone does not establish a retail stalled-write bound.

    This driver's `PacketWriter` rejects an expired deadline before sending
    and bounds a pending send with the remaining write-operation budget.
    Language batches and transaction requests additionally subtract
    serialization/send/finish time before reading their response. This
    intentionally avoids granting a second full budget after a slow send.
    Expiry reports `HYT00`; an unsafe partial write retires the transport
    without further protocol writes. Cancellation settlement has a separate
    budget, so this is not an exact whole-API-call deadline.

    The scope is wider than connection-owned requests: the same writer
    bounds statement and bulk-copy packets. Language batches, transaction
    requests, and array-bound prepared batches subtract send time; other RPC
    requests (`sp_executesql`, single-row `sp_execute`, stored-procedure and
    catalog calls) bound their send but do not subtract it from the response
    budget. These paths therefore need not have identical total elapsed limits
    for `SQL_ATTR_QUERY_TIMEOUT`. No cross-RPC accounting change is implied by
    this decision.

    **Evidence limit:** the reference comparison is source-only, not measured
    retail parity. Mock regressions cover expiry before sending, stalled
    sends, and a 700 ms send plus 700 ms response under a one-second budget.
    A connected stalled-write and combined-delay comparison with the
    CI-pinned retail build, recording `SQL_DRIVER_VER`, remains outstanding.
    Human parity sign-off has not been recorded. Tracked in AB#49298.

40. **Rebinding a TVP that is the last bound parameter does not preserve
    parameter focus on msodbcsql 18.07.0001.** A measured end-to-end attempt
    accepts the second `SQLBindParameter`, then returns IM020 when the same
    statement is focused again. In msodbcsql, `SQLBindParameter` calls
    `UnbindParam` when replacing a TVP child descriptor
    (`sqlcdesc.cpp:3230-3247`); `UnbindParam` deletes that parameter with
    `PlDeleteI` (`sqlcdesc.cpp:3246`, `sqlcfunc.cpp:1505-1522`), which reduces
    the descriptor's item count only when deleting its last item. The next
    focus validation rejects an ordinal beyond that count
    (`sqlcdesc.cpp:3478-3509`). This explains the measured last-parameter
    case; it does not establish that rebinding a non-last TVP behaves the same.
    This driver treats the new TVP bind as a fresh identity, clears the prior
    catalog/schema, and supports rebinding its child columns under the caller's
    default schema. `RebindingUnqualifiedTypeClearsPreviousSchema` now asserts
    successful execution on this driver and IM020 on the msodbcsql comparison
    leg, keeping the reference behavior measured. No existing call sequence is
    changed. The runtime evidence was collected with the C++ test against the
    local SQL Server and ODBC Driver 18.07.0001. Tracked in AB#49353.

41. **A truncated `SQL_CA_SS_DATA_CLASSIFICATION` read reports `01004`.**
    msodbcsql's `SQLGetDescFieldW` copies the prefix, reports the full length,
    and returns `SQL_SUCCESS_WITH_INFO`, but posts `IDS_S1_004`
    (`sqlcdesc.cpp:5240-5256`), which surfaces as `HY004` "Invalid SQL data
    type". This driver returns the same prefix, length and return code with
    `01004`, the state ODBC defines for truncated output, so an application
    that tests for truncation finds it. A negative `BufferLength` is treated
    as no room and reported the same way, as the driver's other string fields
    do; msodbcsql faults on it with an access violation (the Driver Manager
    does not check this driver-specific field). Measured on Windows msodbcsql
    18.07.0001 against SQL Server 2022; `ShortBufferSqlState` asserts each
    driver's state. Chosen by the change author; maintainer sign-off is
    pending review.

42. **DATACLASSIFICATION data is validated rather than passed through.**
    msodbcsql copies the token payload without checking it (`Parse.cpp`
    `ProcessDataClassification`, `sqlctokn.cpp` `OnDataClassification`).
    mssql-tds validates the token before the IRD sees it, and the IRD payload
    is rebuilt from that metadata in the [MS-TDS] 2.2.7.5 layout. Four cases
    differ from msodbcsql:
    - An out-of-range dictionary index or an undefined rank is a protocol
      error that retires the connection; only a non-compliant server sends
      either.
    - A token that classifies more columns than the result set has is
      dropped with a warning, so the IRD reports `HY091` where msodbcsql
      returns the bytes.
    - An unpaired UTF-16 surrogate in a label or information-type name is
      returned as U+FFFD where msodbcsql returns the original code unit.
      SQL Server stores these names as `nvarchar`, so a compliant server can
      send one.
    - A name of 128 UTF-16 units, the longest SQL Server accepts for a label
      or information type, is returned verbatim. msodbcsql 18.07.0001 handles
      127 units but returns `HYT00` once the query timeout expires for 128,
      against SQL Server 2022 (270 and 272-byte payloads for a one-character
      label ID). This driver keeps the correct behavior rather than
      reproducing the failure; `LabelsUpTo128CharactersAreReturned` asserts
      each driver's outcome with a five-second timeout, and
      `names_up_to_255_units_are_returned_verbatim` covers every length a
      `B_VARCHAR` can encode.

    For well-formed names shorter than 128 UTF-16 units the payload is
    byte-identical to msodbcsql's;
    measured at versions 1 and 2 on msodbcsql 18.07.0001 and SQL Server 2022.

    Block cursors also differ. With `SQL_ATTR_ROW_ARRAY_SIZE` above 1,
    msodbcsql reads the result through a server cursor, whose results carry no
    classification, so its IRD reports `HY091` from the execute on. This
    driver streams the result for every rowset size and reports the
    classification. When a started transaction ends, the classification goes
    once the driver has read the last row, which for a block cursor is the
    fetch of the last rowset rather than the `SQL_NO_DATA` after it; msodbcsql
    has no equivalent to match. `BlockCursorsReportTheClassificationOnlyInThisDriver`
    asserts each driver's outcome.

43. **`SQLMoreResults` reports a statement's unread trailing error and keeps
    the batch.** After a fetch delivers a row from a plain batch, the
    statement's row set can still end in a SQL Server error, with more
    statements after it. msodbcsql's `SQLMoreResults` closes the open cursor
    first (`Sql/Ntdbms/sqlncli/odbc/sqlcresl.cpp`, `ExportImp::SQLMoreResults`,
    lines 196-199). It then returns `SQL_NO_DATA` once no result is pending
    (lines 239-246), with no diagnostic. The later statements' results stay
    unread, and the connection stays busy: another statement's execute fails
    with "Connection is busy with results for another command" until this
    statement is freed.

    This driver returns `SQL_ERROR` with the error and positions on the
    failed statement's error result. The next `SQLMoreResults` continues with
    the batch. Both drivers already report a statement that fails between
    results that way, and the rest of the batch stays reachable. A fetch that
    reads the error first behaves as in msodbcsql: `SQL_ERROR`, then
    `SQL_NO_DATA`, then `SQLMoreResults` reaches the next statement.

    With nothing after the failed statement, including a row set that fails
    inside `EXEC sp_executesql`, msodbcsql's `SQLMoreResults` still returns
    `SQL_NO_DATA` with no diagnostic, and the connection stays busy until the
    statement is freed. This driver returns `SQL_ERROR` with the error and
    ends the batch, so the connection is free.

    **Evidence level: measured.** Windows msodbcsql 18.07.0001, loaded
    directly without a Driver Manager, against SQL Server 2025
    (`17.00.4025`). The batch was `SET NOCOUNT ON; SELECT n, 1/(2-n) AS q FROM
    (VALUES(1),(2),(3)) t(n); SELECT 42 AS v;`, read by a single-row bound
    fetch and by a block fetch sized before or after execution, and
    `EXEC sp_executesql N'SELECT n, 1/(2-n) AS q FROM (VALUES(1),(2),(3)) t(n)'`
    with nothing after it, read by a single-row bound fetch.
    `more_results_reports_a_deferred_continued_error_then_continues` and
    `more_results_reports_a_deferred_error_that_ends_the_batch` pin this
    driver's sequences. Chosen by the change author for
    [AB#45309](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/45309);
    maintainer sign-off is pending review.

44. **A row set's trailing error that ends the batch frees the connection one
    fetch earlier.** A fetch can deliver the last row before a SQL Server
    error when nothing in the response follows that error but its
    completion. Examples are a batch-aborting error (`XACT_ABORT`, a
    conversion error), the batch's last statement, and a statement inside
    `EXEC` or `sp_executesql` whose procedure then returns. msodbcsql caches
    an ERROR token that follows a processed row for the next fetch
    (`Sql/Ntdbms/sqlncli/odbc/sqlctokn.cpp`, `OnMessage`, lines 3157-3183,
    `TDS_DELAYERROR`), so its read-ahead stops there and the connection stays
    busy until that fetch: in between, another statement's execute fails with
    "Connection is busy with results for another command".

    This driver's read-ahead reads past the error to the end of the response,
    so the connection is free as soon as the fetch that delivered the row
    returns. The error is still reported by the next fetch, and the fetches
    return what msodbcsql's do: the rows, then `SQL_ERROR`, then
    `SQL_NO_DATA` from the open cursor. A batch with more statements after
    the error keeps the connection busy in both drivers, and so does a T-SQL
    procedure whose failing SELECT is followed by its own count DONEINPROC.
    The connection is held only while part of its response is unread
    (AB#47508); holding it longer would refuse other statements without
    changing what any call on this one returns. The batch-aborting and
    last-statement cases predate
    [AB#45309](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/45309).

    **Evidence level: measured.** Windows msodbcsql 18.07.0001, loaded
    directly without a Driver Manager, against SQL Server 2025
    (`17.00.4025`). The statement was `SELECT n, 1/(2-n) AS q FROM
    (VALUES(1),(2),(3)) t(n)` as a plain batch's last statement, through
    `EXEC sp_executesql` and `EXEC('...')`, under `SET XACT_ABORT ON`, and
    with a conversion error in place of the division, each read by a
    single-row bound fetch. The `sp_executesql` form was also read by a block
    fetch sized after execution and by unbound fetches with and without
    `SQLGetData`.
    `bound_fetch_releases_a_procedure_its_failed_row_set_ends` and
    `block_fetch_releases_a_procedure_its_failed_row_set_ends` pin this
    driver's sequence; `FailedProcedureRowSetReleasesTheConnection` checks
    the behavior both drivers share. Chosen by the change author for
    AB#45309; maintainer sign-off is pending review.

45. **Invalid narrow bytes from the server decode to U+FFFD per WHATWG.**
    When a `char`/`varchar` value holds bytes that are invalid in its
    collation's code page, both drivers replace them and return `SQL_SUCCESS`
    with no diagnostic; neither raises `22018`. The replacement can differ;
    the measured cases are:
    - Under CP932, msodbcsql uses Windows best-fit decoding: an unassigned
      byte such as `0xFF` becomes U+F8F3, and a lead byte followed by an
      invalid trail (`0x8241`) becomes U+30FB, consuming the ASCII trail.
      This driver decodes with `encoding_rs`, which follows the WHATWG
      Encoding Standard: `0xFF` becomes U+FFFD, and `0x8241` becomes U+FFFD
      followed by `A`, keeping the ASCII byte.
    - Under a UTF-8 collation, the encoded surrogate `ED A0 80` becomes two
      U+FFFD in msodbcsql and three in this driver, one per maximal invalid
      subsequence as WHATWG specifies. Other invalid UTF-8 replaces the same
      way in both drivers.

    The same decoders serve every route, so `SQL_C_WCHAR` and a narrow target
    in another code page see the same characters, bound or through
    `SQLGetData`. Keeping the ASCII trail byte preserves data a best-fit
    decoder discards, and U+FFFD is what an application checking for lossy
    conversion looks for; reproducing the Windows best-fit tables would also
    make the output depend on the client OS. Before AB#49106 an invalid UTF-8
    value panicked inside the driver; it now decodes lossily. Entry 22 is the
    encode-direction counterpart, and entry 24 covers collations with no
    mapped encoding.

    **Source.** For a `char`/`varchar` column read as `SQL_C_WCHAR`,
    msodbcsql's `InternalGetColData` (`odbc/sqlcdata.h`, `StringType` arm)
    switches the connection's server code page to the column's `ColumnCP` and
    calls `Xlat` (`odbc/sqlcfunc.cpp`). `TranslateParam`'s char-to-Unicode
    branch then calls `SystemLocale::ToUtf16(cpSrc, ...)` and fails only on a
    zero return. On Windows, `ToUtf16` (`Common/include/Localization.hpp`)
    reaches `FastAsciiMultiByteToWideChar` (`LocalizationImpl.hpp`), which
    passes `MultiByteToWideChar` `MB_PRECOMPOSED`, or `0` for UTF-8, but never
    `MB_ERR_INVALID_CHARS`. Windows NLS therefore substitutes instead of
    failing, which produces the best-fit characters and the two U+FFFD above.
    The non-Windows `ToUtf16` (`LocalizationImpl.hpp`) decodes UTF-8 with
    `SystemLocale::Utf8To16`, which validates a three-byte sequence only after
    consuming it. By that reading, Linux and macOS turn `ED A0 80` into one
    U+FFFD, and convert other code pages through iconv. As in entry 22, the
    reference driver's replacement depends on its platform.

    **Evidence level: measured on Windows; source-only elsewhere.** Windows
    msodbcsql 18.07.0001 against SQL Server 2025 (`17.00.4025`), reading
    values stored through `varbinary` literals into `Japanese_90_BIN` and
    `Latin1_General_100_CI_AS_SC_UTF8` columns, bounded and `varchar(max)`.
    Only CP932 and UTF-8 were measured. The `MultiByteToWideChar` call above
    is the same for every narrow code page, so msodbcsql substitutes rather
    than fails for the others this driver maps (437, 850, 874, 936, 949, 950,
    1250–1258), but which characters each produces is unmeasured and may
    differ from this driver's as CP932's do. SQL Server will not store a
    trailing CP932 lead byte, and rejects some invalid UTF-8, such as a lone
    `0x80`, in a bounded column (error 9833), so those cases need a mock
    server. `MalformedServerBytesDecodeWithoutError`
    (`mssql-odbc/tests/e2e/tests/client_code_page_test.cpp`) asserts each
    driver's characters; `utf8_decode_replaces_invalid_sequences`
    (`mssql-tds/src/datatypes/sql_string.rs`) and
    `bound_client_text_replaces_invalid_utf8`
    (`mssql-odbc/src/api/fetch_scroll.rs`) pin this driver's decoding. The
    Linux CI reference leg skips that suite because msodbcsql there takes its
    code page from the process locale, so the non-Windows reading above is
    unmeasured; running the same values against Linux msodbcsql under a UTF-8
    and a CP932 locale would close it. Chosen by the change author for
    [AB#49106](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/49106);
    maintainer sign-off is pending review.

46. **Setting isolation while a driver-begun transaction is open reopens it
    under the new level.** In manual-commit mode that empty transaction is open
    after the autocommit OFF switch and, with `SQL_COPT_SS_AUTOBEGINTXN`, after
    every `SQLEndTran`. msodbcsql (`sqlcmisc.cpp`, `SQL_ATTR_TXN_ISOLATION`)
    sends only the SET inside it; for SNAPSHOT, SQL Server accepts the SET and
    then fails the next data access with 3951 (`42000`). This driver's
    `set_txn_isolation` rolls the empty transaction back, sends the SET, and
    begins again, so the next statement succeeds. The four ODBC-standard levels
    behave the same on both drivers. The deviation predates the `SQLEndTran`
    fold, via the autocommit switch; the fold makes it reachable after every
    `SQLEndTran`.

    **Evidence level: measured.** msodbcsql 18.07.0001 against SQL Server 2022
    with `ALLOW_SNAPSHOT_ISOLATION ON`: autocommit OFF, SNAPSHOT, then `SELECT`
    returns `42000`/3951 there and succeeds here; the same after an insert and
    `SQLEndTran(SQL_COMMIT)`. Not in e2e, which cannot assume a
    snapshot-enabled database. Recorded by user decision for
    [AB#50902](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50902);
    maintainer sign-off is pending review.

47. **A commit or rollback that loses the connection reports `08007`;
    msodbcsql reports `08S01`.** This covers `SQLEndTran`, and enabling
    `SQL_ATTR_AUTOCOMMIT` while the application's transaction is open.
    msodbcsql has no `08007` resource. Its request fails in the network
    layer, which posts `IDS_08_S01` (`tds/TdsSend.cpp:1246`,
    `tds/Parse.cpp:1449`). ODBC defines `08007` as a connection failure
    during a transaction, so it tells the application that the transaction's
    outcome is unknown; `08S01` does not.

    **Evidence level: measured.** Windows msodbcsql 18.07.0001 against SQL
    Server 2022 (`16.0.1220.3`), `ConnectRetryCount=0`, after the session was
    `KILL`ed from another connection: commit, rollback, and enabling
    autocommit each returned `08S01` there and `08007` here.
    `failed_autocommit_commit_does_not_strand_the_local_transaction_flag`
    (`mssql-odbc/src/api/txn.rs`) pins this driver's state. Retained
    pre-existing behaviour by the change author for
    [AB#50903](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50903);
    maintainer sign-off is pending review.
48. **An IPD vector record's size is the client buffer size in both
    directions.** msodbcsql keeps one size for an IPD vector record, read and
    written through `SQL_DESC_LENGTH`, `SQL_DESC_OCTET_LENGTH` and
    `SQL_DESC_PRECISION`, but mixes two units in it. `SQLBindParameter`
    stores the client size `ColumnSize`, and `SendParamList` reads the field
    as a client size (`odbc/sqlccmd.cpp:7683`). The descriptor setters,
    however, store the wire size (`ConvertVectorUserSizeToTdsSize`,
    `odbc/sqlcdesc.cpp:1783-1860`), and the getter converts back as if the
    stored value were always a wire size. So after a bind with `ColumnSize` 28
    (three dimensions), the IPD reads 36 (56 for FLOAT16). And an output
    vector sized through `SQL_DESC_LENGTH` 32 (four dimensions) is declared
    `vector(2)`, which the server rejects with `42204`. This driver always
    stores and reads the client size: the bound record reads 28, and the
    output parameter is declared `vector(4)` and returns its value. The setter
    checks match msodbcsql exactly: a size below
    `sizeof(SQL_SS_VECTOR_STRUCT)` is refused with `22027` and nothing
    changes. A size whose wire form reaches `SQL_PREC_VECTOR` is stored and
    then reported as `22027`, which also refuses the largest valid vector on
    this path. The three fields alias, and `SQL_DESC_PRECISION` reads the
    size truncated to an `SQLSMALLINT`. `SQLSetDescRec` sets the size from
    its `Precision` argument and does not keep `Length`, as msodbcsql's
    `SetIPDRec` does (`odbc/sqlcdesc.cpp:475`, `:3318`). The same rules apply to a focused
    table-valued parameter column's IPD.

    **Evidence level: measured.** Windows msodbcsql 18.07.0001 against Azure
    SQL Database with `VectorTypeSupport=v2`: 60 setter scenarios (three
    fields, FLOAT32 and FLOAT16, sizes 8 through 1,000,000, plus focused TVP
    columns) agree on return code, SQLSTATE, stored value and execution. They
    differ only in the post-bind read-back above. `SQLSetDescRec` was measured
    in the same environment on an IPD vector record later executed as an
    `OUTPUT` parameter, with (`Length`, `Precision`) = (0, 28), (40, 28) and
    (28, 0). The first two read 36 there and 28 here (the read-back units
    difference above), and both drivers declare `vector(3)` and return the
    value. (28, 0) reads 8 there and 0 here, and both refuse the execution:
    msodbcsql with `22028`, because its 16-bit dimension arithmetic wraps
    (`odbc/sqlccmd.cpp:7684-7685`), and this driver with `22027` for a size
    below `sizeof(SQL_SS_VECTOR_STRUCT)`. Pinned by
    `ipd_vector_size_aliases_match_msodbcsql`,
    `focused_ipd_vector_size_aliases_match_msodbcsql`
    (`mssql-odbc/src/api/set_desc_field.rs`) and
    `ipd_vector_record_takes_its_size_from_precision`
    (`mssql-odbc/src/api/set_desc_rec.rs`). Decided by the change author for
    [AB#50911](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50911);
    maintainer sign-off is pending review.
49. **An untyped NULL vector input preserves its IPD vector type.** With
    `StrLen_or_IndPtr` at `SQL_NULL_DATA` and `ParameterValuePtr` null, both
    drivers declare ordinary input as `varchar(max)` NULL, ignoring
    `ColumnSize` and `DecimalDigits` (`odbc/sqlccmd.cpp:7289-7300`). This driver
    keeps the IPD's vector type and dimension instead of mutating its type to
    `varchar`, so `SQL_CA_SS_VECTOR_DIMENSION` remains readable without
    changing the application binding. A NULL with a struct and a NULL supplied
    through `SQLPutData` remain typed vectors. TVP cells are unchanged.

    **Evidence level: measured** for ordinary NULL result metadata and
    untouched output buffers: retail 18.7.1.1 (`SQL_DRIVER_VER=18.07.0001`)
    and this driver, Windows x64 against Azure SQL with v2. The IPD-type
    difference is source-based. Pinned by
    `null_pointer_vector_rpc_ignores_shape_but_dae_remains_typed` and
    `VectorTest.NullValuePointerIgnoresVectorShapeForOrdinaryInput`.
    Tracked in [AB#52026](https://dev.azure.com/SqlClientDrivers/mssql-rs/_workitems/edit/52026).
    Decided by the change author for
    [AB#50911](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50911);
    maintainer sign-off is pending review.
50. **Vector parameters honour `SQL_ATTR_PARAM_BIND_OFFSET_PTR` when choosing
    their declared shape.** msodbcsql reads the struct for the declaration
    from the un-offset bound address (`lpbindinfo->rgbValue`,
    `odbc/sqlccmd.cpp:7743-7755`), then sends the offset data. So a bind
    offset that moves to a vector of a different dimension fails at the
    server with `42204` ("The vector dimensions 3 and 4 do not match"). This
    driver applies the offset to both, so the execute succeeds, and the IPD's
    `SQL_CA_SS_VECTOR_DIMENSION` reports the shape that was sent.

    **Evidence level: measured.** Same environment as entry 48, prepared and
    direct execution. Decided by the change author for
    [AB#50911](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50911);
    maintainer sign-off is pending review.

51. **An output or data-at-execution vector's `ColumnSize` is not truncated
    to 16 bits.** For these parameters msodbcsql derives the dimension from
    `ColumnSize` after casting it to `USHORT` (`odbc/sqlccmd.cpp:7684-7685`,
    `:7706-7708`), and neither driver bounds a vector's `ColumnSize` at bind
    (`CheckSqlPrecScale` has no vector case, `odbc/sqlcdesc.cpp:11834`). So
    msodbcsql declares an output vector bound with `ColumnSize` 65,564 as
    `vector(3)` and the call succeeds, and sends a declaration the server
    rejects with `42000` for 65,536 or 1,000,000. This driver refuses all
    three with `22028` before sending, since a size above 65,535 is not a
    vector dimension it can declare. The same holds when the size is set
    through `SQL_DESC_LENGTH`, which both drivers store after reporting
    `22027` (entry 48).

    **Evidence level: measured.** Same environment as entry 48, an `OUTPUT`
    parameter of a procedure declaring `vector(3)`, sizes 28, 65,536,
    65,564 and 1,000,000 through both `SQLBindParameter` and
    `SQL_DESC_LENGTH`. Pinned by `vector_metadata_round_trips_dimensions`
    (`mssql-odbc/src/conversion/param_convert.rs`). Decided by the change author for
    [AB#50911](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50911);
    maintainer sign-off is pending review.

52. **A data-at-execution vector whose `SQLPutData` struct does not match its
    binding is refused by the driver, and `SQL_LEN_DATA_AT_EXEC(0)` is
    treated as data-at-execution.** Both drivers declare a data-at-execution
    vector from `ColumnSize` and `DecimalDigits` (`odbc/sqlccmd.cpp:7704-7708`,
    `:7725`), and both refuse a `SQL_LEN_DATA_AT_EXEC(n)` that implies another
    dimension with `22027` when the statement executes (`:7712-7723`).
    Two cases differ:
    - A struct put with a different dimension or base type: msodbcsql sends
      it under the binding's declaration, and the server fails the final
      `SQLParamData` with `42000`. This driver validates before sending and
      fails the same call with `22027` for the
      dimension or `22029` for the base type.
    - `SQL_LEN_DATA_AT_EXEC(0)`, which is -100: msodbcsql's vector code
      compares strictly below that value (`:7699`, `:7712`). So there it
      reads the value pointer as a vector struct, and a token that is not a
      struct sized to `BufferLength` fails the execute with `22027`. This
      driver treats -100 as data-at-execution like every other length and
      takes the shape from `ColumnSize`, because a data-at-execution value
      pointer is an application token it must not dereference.

    msodbcsql retains the binding's IPD dimension after a deferred value is
    rejected; this driver's pre-admission rollback is described in entry 53.

    **Evidence level: measured.** Same environment as entry 48, direct
    data-at-execution calls with matching and mismatching shapes and lengths.
    Pinned by
    `a_data_at_exec_vector_is_shaped_by_its_binding` and
    `a_data_at_exec_vector_skips_the_struct_check`
    (`mssql-odbc/src/conversion/param_convert.rs`). Decided by the change author for
    [AB#50911](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50911);
    maintainer sign-off is pending review.

53. **A prepared vector parameter re-prepares when its `ColumnSize` or
    `DecimalDigits` changes, and its `BufferLength` is checked on every
    execution.** msodbcsql re-prepares a vector parameter only when its
    parameter type or SQL type changes: `ParamInfoSnapshot::FHasChanged`
    compares `ColumnSize` and `DecimalDigits` only for the character, binary
    and decimal types (`odbc/sqlcprot.h:1681-1704`, called at
    `odbc/sqlcdesc.cpp:3346`). So after its first execution a prepared
    statement keeps that execution's vector declaration. Rebound with
    `ColumnSize` for four elements and a four-element struct, it fails at the
    server with `42000` (42204 "The vector dimensions 4 and 3 do not match").
    Rebound with `DecimalDigits` 1 and a FLOAT16 struct, it still sends and
    returns FLOAT32. This driver treats a changed `ColumnSize` or
    `DecimalDigits` as a new parameter definition, as it does for every other
    type, so both re-executes send the new shape and succeed.

    A struct rebound or rewritten with another dimension under the same
    `ColumnSize` and `DecimalDigits` reuses the plan in both drivers and fails
    at the server with 42204. The IPD's `SQL_CA_SS_VECTOR_DIMENSION` keeps the
    plan's dimension in both, because it is recorded only while declaring
    (`odbc/sqlccmd.cpp:7755`), which a re-execute through `sp_execute` does
    not do. For the same reason msodbcsql checks `BufferLength` against the
    struct (`:7745-7753`) only on an execution that declares. On a
    re-execute, a `BufferLength` that no longer matches an unchanged struct
    is accepted there, although the first execution of the same binding
    fails with `22027`. This driver applies that check on every execution, so
    the re-execute fails with `22027` too.

    Whether a request declares is asked of the claimed connection after
    statement-option and timeout setup (`TdsClient::reuses_prepared`): a reconnect or connection reset
    clears the plan's handle, so that execute re-declares through
    `sp_prepexec` and records the struct's dimension, as msodbcsql does when
    it re-prepares after recovery (`FIsReprepareRequired`,
    `odbc/sqlcfunc.cpp:886-893`, from `SQLExecute` at
    `odbc/sqlccmd.cpp:1893`). Only a socket that dies between that check and the
    send re-declares without the record; the value sent is correct either
    way.

    msodbcsql records a DAE binding's dimension before `SQL_NEED_DATA`
    (`SendParamList`, `odbc/sqlccmd.cpp:7696-7725`) and retains it after
    a rejected deferred value or `SQLCancel`. This driver also exposes that
    dimension at `SQL_NEED_DATA`, but restores the previous dimension when
    buffered DAE fails or is cancelled before target-request admission.
    This intentionally makes IPD updates transactional with admission:
    an unsent execution does not replace the previous dimensions, while an
    admitted request retains the declared dimensions even on `22031`.
    All-ignored arrays retain their existing declaration-only update. Pinned by
    `vector_dimensions_follow_request_admission_and_array_declaration`
    (`mssql-odbc/src/api/txn.rs`), specifically `deferred_conversion`,
    `deferred_mixed_conversion`, `deferred_put_error`, and `deferred_cancel`
    for buffered DAE.
    Maintainer sign-off for this deviation
    is pending under
    [AB#52026](https://dev.azure.com/SqlClientDrivers/mssql-rs/_workitems/edit/52026).

    Both drivers retain declaration-time dimensions for
    all-conversion-failed arrays; a failed struct-size check leaves the prior
    dimension unchanged. For header-only `SQL_C_BINARY`, retail returns
    `HY090`, while this driver retains the specific `22027` vector-buffer
    error. The all-failed case is pinned by
    `VectorTest.AllFailedVectorArraysKeepTheDeclarationDimension`.

    **Evidence level:** rebind, buffer-size and all-conversion-failed outcomes
    measured in the environment of entry 48; admission rollback tested with
    scripted clients; session recovery checked against reference source,
    not measured live. Reference DAE cancellation retention is source-based;
    retail IPD read-back after DAE cancellation remains to be measured.
    Rebind and size behavior are pinned by
    `a_vector_value_checks_buffer_length_before_its_shape`
    (`mssql-odbc/src/conversion/param_convert.rs`) and
    `only_a_reused_plan_handle_keeps_the_ipd_vector_dimension` and
    `a_vector_column_size_or_scale_rebind_invalidates_a_materialized_plan`
    (`mssql-odbc/src/api/execute.rs`), and
    `reuses_prepared_requires_a_live_handle_on_a_live_connection`
    (`mssql-tds/src/connection/tds_client/tests/prepared_execution.rs`). Decided by the change author for
    [AB#50911](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50911);
    maintainer sign-off is pending review.

54. **A second `SQLPutData` for a data-at-execution vector fails and ends the
    sequence.** Both drivers refuse the second contribution with `HY019`
    ("Non-character and non-binary data sent in pieces";
    `ValidatePutDataLength`, `odbc/sqlccmd.cpp:11220-11225`, suppressed only
    for the first call at `:4731-4738`). With a declared length
    (`SQL_LEN_DATA_AT_EXEC(n)`) the running total is checked first, so a
    contribution that takes the total past `n` fails with `22026` instead
    (`:4539-4553`). Through a Driver Manager, a failed `SQLPutData` ends the
    sequence: the final `SQLParamData` gets `HY010` from the Driver Manager,
    and in both drivers the statement can be executed again and another
    statement on the connection runs. This driver ends its own sequence on
    either error, as it does for every other `SQLPutData` failure, so it
    releases the connection.

    Loaded without a Driver Manager, msodbcsql keeps the sequence open
    instead. After `HY019` its final `SQLParamData` succeeds but sends a
    request the server cannot parse (`24000` on `SQLFetch`, then `42000`
    4009 on the next request); after `22026` its final `SQLParamData`
    returns `22026` again. Here the final `SQLParamData` returns `HY010`.

    **Evidence level: measured.** Same environment as entry 48,
    `SQLExecDirect("SELECT ?")` with a `SQL_DATA_AT_EXEC` or
    `SQL_LEN_DATA_AT_EXEC(28)` vector bound as `SQL_C_SS_VECTOR` and as
    `SQL_C_BINARY`, two `SQLPutData` calls, the final `SQLParamData`, then
    `SELECT 1` on the same statement without `SQLCancel` and on a second
    statement, each on a fresh connection, loaded directly and through the
    Windows Driver Manager. Pinned by
    `a_second_vector_put_fails_and_ends_the_sequence`,
    `vector_dae_rejects_null_concatenation_and_excess_declared_length`
    (`mssql-odbc/src/api/put_data.rs`), and
    `VectorTest.DataAtExecutionBothCTypesAndDeclaredLengthExcess`
    (`mssql-odbc/tests/e2e/tests/vector_test.cpp`). Decided by the change author for
    [AB#50911](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50911);
    maintainer sign-off is pending review.

55. **The pre-request liveness probe is skipped for 1 s after the last server
    response, where msodbcsql polls at most every 5 ms.** With session
    recovery negotiated and `ConnectRetryCount > 0`, both drivers poll the
    socket before a request to reconnect a connection the server closed while
    idle. msodbcsql's `CheckConnection(false)` polls only when
    `GetTickCount() - last > CHECK_CONNECTION_INTERVAL` (5 ms), where `last`
    is set after every poll, at login and at recovery, never by ordinary I/O
    (`tds/TdsParser.h:1263-1282,1456`; `odbc/connectionrecoverymanager.cpp:747`;
    `tds/netconn.cpp:1405`; `tds/Parse.cpp:715`). This driver skips the poll
    while the last complete server response, login or recovery is at most
    1 s old. SqlClient also counts from the last successful I/O, with a 5 ms
    window (`CheckConnectionWindow`,
    `TdsParserStateObject.ValidateSNIConnection`); JDBC uses 15 s. Both
    drivers miss a close that arrives inside their window, and that request
    fails instead of reconnecting first; the next request recovers. Here a
    server-side close (KILL, failover, restart) within 1 s of a response
    fails the next request, where msodbcsql usually polls and recovers
    transparently. Back-to-back requests here never poll, where msodbcsql
    polls about once every 5 ms. The connection-dead attributes follow
    msodbcsql's split: `SQL_ATTR_CONNECTION_DEAD` reports the cached verdict,
    and the forced probe, `SQL_COPT_SS_CONNECTION_DEAD`
    (`CheckConnection(true)`, `odbc/sqlcmisc.cpp:3133-3175`), polls the
    socket regardless of the window when the client is parked on the
    connection. A dead verdict already recorded is returned without polling
    again; a client leased to an in-flight request, or a stream with no
    non-consuming check, reads `SQL_CD_FALSE`, which means "not known dead",
    not "alive". A probe that finds the socket closed makes the next request
    recover even inside the window, and leaves `SQL_ATTR_CONNECTION_DEAD`
    reading alive until a request fails. An application that needs a close
    inside the window seen before its next request can read
    `SQL_COPT_SS_CONNECTION_DEAD` first
    ([AB#52138](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/52138)).
    Parity was measured only for an idle connection the server killed: the
    `ForcedProbe*` tests in `session_recovery_test.cpp` pass on both drivers
    over TCP on Windows, against msodbcsql `SQL_DRIVER_VER` 18.07.0001. The
    TCP probe peeks the receive queue, as msodbcsql's Unix SNI path does, so
    a close queued behind unread bytes reads alive until those bytes are
    read. msodbcsql on Windows instead checks `WSAPoll(POLLWRNORM)` for
    `POLLERR`/`POLLHUP`/`POLLNVAL` (`sni_tcpwsaprovider.cpp`); that case was
    not measured.
    The window counts from when the client frames the final
    packet, not when it arrived, so a close that occurs while a response's
    tail sits unread in client buffers is also missed if the next request
    follows within 1 s of reading it; SqlClient has the same exposure. Chosen
    because a server response is better evidence of a live connection than a
    poll, and idle-timeout disconnects never come within 1 s; maintainers
    preferred fewer polls over transparent recovery from a close that soon
    after a response. Approved by the project owner on 2026-12-15 (window
    counted from the last response) and 2026-12-17 (1 s interval, requested in
    PR #947 review) for
    [AB#51038](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/51038).

56. **Idle recovery preserves permanent login errors.** msodbcsql discards
    server errors during recovery (`odbc/sqlctokn.cpp:3724-3731`) and retries
    failed opens other than cancellation (`ConnectionRecoveryManager::Recover`
    in `odbc/connectionrecoverymanager.cpp:1013-1067`). With `ConnectRetryCount=2`,
    removing the test login after disconnecting an idle SQL Server 2022 session
    produced two recovery connections and `08S01` then `IMC01` through the Windows
    Driver Manager (retail 18.7.1.1, `SQL_DRIVER_VER=18.07.0001`).
    This driver (`18.6.2.1`) made one recovery connection and returned `28000`
    with native error 18456. Recovery uses the same transient-error policy as
    initial login: retrying a permanent rejection delays the actionable server
    error and can hide it behind a generic failure. This applies even when
    pending statement cleanup triggers recovery. Pinned by
    `pending_cleanup_preserves_rejected_login_without_retrying_the_command`
    in `src/api/catalog_procedure/tests.rs`. Existing policy retained for
    [AB#50295](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/50295).

57. **A block cursor requested before execute is not a server cursor.** With
    `SQL_ATTR_ROW_ARRAY_SIZE` or `SQL_ROWSET_SIZE` above 1 before a direct
    execute, or before both `SQLPrepare` and `SQLExecute`, msodbcsql asks for a
    server cursor. SQL Server declines one for a procedure call, and msodbcsql
    returns `SQL_SUCCESS_WITH_INFO` from the execute with `01000` (native 16954,
    "Executing SQL directly; no cursor."). This driver has no server cursors and
    returns `SQL_SUCCESS`. Both drivers then read the procedure's return tokens
    only when `SQLMoreResults` ends the batch, so a truncated or unconvertible
    output is reported there (`SQL_NO_DATA` with `01004`, or `SQL_ERROR` with
    `22018`), whether or not the row set is empty, and the fetches report
    nothing. When the batch starts with a count, msodbcsql's execute lands on a
    separate result carrying the `01000` (`SQLRowCount` -1) and reaches the
    count one `SQLMoreResults` later; this driver's execute lands on the count.
    Measured with `SQL_DRIVER_VER` 18.07.0001 against SQL Server
    17.00.4025 LocalDB. Pinned by
    `ExhaustedFastPathReportsConversionWarningsAndErrorsOnce` in
    `tests/e2e/tests/output_params_test.cpp`; see
    [PR #1128](https://github.com/microsoft/mssql-rs/pull/1128).

58. **A `decimal` or `numeric` whose integer digits do not fit a `SQL_C_WCHAR`
    buffer reports `22003`.** msodbcsql truncates these values to text by
    stripping trailing fractional zeros and then the decimal point before
    reporting `01004`, and reports `22003` when only integer digits are left
    and they do not fit (`ConvertToChar` and `SizeToFit` in
    `odbc/sqlccnvt.cpp`). This driver follows those rules for bound columns,
    procedure output parameters and `SQLGetData` delivered as `SQL_C_CHAR` or
    `SQL_C_WCHAR` (`fit_text` in `src/conversion/numeric_text.rs`), with one
    exception.
    Through `SQL_C_WCHAR`, msodbcsql returns `SQL_SUCCESS` with only the
    leading digits that fit and their byte length:
    `CAST(12345 AS DECIMAL(10,0))` into a 6-byte buffer arrives as `12` with
    indicator 4, where the same value into a 3-byte `SQL_C_CHAR` buffer is
    `22003`. This driver reports `22003`
    for both targets, because a success that silently drops integer digits
    hands the application a wrong number with nothing to signal it.
    Measured against msodbcsql 18.7.1.1 (`SQL_DRIVER_VER` `18.07.0001`):
    188 of 4,032 bound and `SQLGetData` cases and 20 of 252 output-parameter
    cases, all of this shape; every other case matches `fit_text`.
    `ConvertToWChar` narrows through
    `ConvertToChar`, but the caller that turns its `22003` into success was
    not traced, so the measurement is the evidence here. Pinned by
    `bound_row_writer_truncates_exact_numerics_like_msodbcsql`,
    `get_data_number_text_matches_msodbcsql` and the e2e
    `NumericTextTruncationLiveTest.WcharDecimalIntegerOverflowIsOutOfRange`
    and `NumericTextTruncationLiveTest.GetDataWcharDecimalIntegerOverflow`,
    which assert each driver's result. The diagnostic is the record msodbcsql
    posts for `SQL_C_CHAR`: `[22003]`, native 0, `Numeric value out of range`.
    With any `22003` on either target, this driver leaves the buffer
    unwritten, where msodbcsql writes the digits that fit, terminated
    (`1234567.0000` into 7 bytes arrives as `123456`). Bound columns and
    `SQLGetData` also leave the length untouched, where msodbcsql writes 0;
    a procedure output parameter sets its indicator to 0, as msodbcsql does
    (`output_params::write_value`), which is `SQLBindParameter`'s shared
    length/indicator; an octet-length pointer bound separately through the
    APD stays untouched. ODBC leaves both undefined after
    `SQL_ERROR`. Measured through `SQLGetData`, and pinned by the untouched
    buffer and length in `get_data_number_text_matches_msodbcsql`.
    Signed off by Theekshna Kotian (product owner) on 2026-12-28 (option A in
    the PR #1197 discussion), and extended to `SQLGetData` on 2026-12-29.
    Bound fetch follows these rules since
    [AB#52262](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/52262),
    `SQLGetData` since
    [AB#52304](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/52304).

59. **After a `SQL_C_DEFAULT` `SQLGetData` call truncates an exact numeric,
    the next call returns an empty success, not `SQL_NO_DATA`.** msodbcsql
    converts a `decimal`, `numeric`, `money` or `smallmoney` value to text once
    and discards what does not fit, so after a `01004` the next `SQLGetData`
    on the column returns `SQL_SUCCESS` with length 0 (an empty string for a
    character target, nothing for another type), and the call after that
    `SQL_NO_DATA`. A character follow-up with no room for the terminator
    (`01004`, length 0) or to a type the number cannot convert to (`07006`)
    leaves the column in that state. This driver does the same. The exception is a first call
    with `SQL_C_DEFAULT`, which for these types means `SQL_C_CHAR`: there
    msodbcsql's next call is `SQL_NO_DATA` at once. The cause is in
    `SQLGetData` (`odbc/sqlcdata.cpp`): after the conversion, a column is marked
    `STMT_ST_GETDATA_DONE` unless `fCType` is `SQL_C_CHAR` or `SQL_C_WCHAR` and
    the call returned `SQL_SUCCESS_WITH_INFO`, and that test sees the
    unresolved `SQL_C_DEFAULT`. This driver resolves `SQL_C_DEFAULT` before
    delivery, so both spellings of the same request behave alike: the
    truncated value's follow-up returns the empty success either way.
    Measured against msodbcsql 18.7.1.1 (`SQL_DRIVER_VER` `18.07.0001`) for
    the four types at every buffer size from 0 to 8 bytes and at 128 bytes. Pinned by the e2e
    `NumericTextTruncationLiveTest.GetDataDefaultTruncationFollowUp`, which
    asserts each driver's result. Signed off by Theekshna Kotian (product
    owner) on 2026-12-29, in the
    [AB#52304](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/52304)
    plan review.

60. **A streamed `SQL_C_WCHAR` value with an odd number of bytes is sent
    whole, and SQL Server rejects the statement.** msodbcsql sends only whole
    UTF-16 code units of a data-at-execution `SQL_C_WCHAR` value, rejoining a
    unit split across pieces, and drops a trailing half unit: the first five
    bytes of UTF-16 `abc` are stored as `ab`. It reports the drop as `01000`
    "SQL_C_WCHAR data has an odd number of bytes; the incomplete last
    character was not sent", which turns `SQL_SUCCESS` into
    `SQL_SUCCESS_WITH_INFO` (`NoteOddWideInput`/`PostOddWideInput` in
    `odbc/sqlccmd.cpp`; msodbcsql bugs 50590 and 50982). This driver streams
    an untranscoded `nvarchar`, `ntext` or `xml` parameter to the server as
    its pieces arrive, with every byte the application supplies, so SQL Server
    fails the statement: `nvarchar` and `ntext` report `42000`, native 8028
    ("The incoming tabular data stream (TDS) remote procedure call (RPC)
    protocol stream is incorrect"), and `xml` reports `42000`, native 9420 (an
    XML parse error). The connection stays usable. The driver does not
    silently change a value it streams; the error surfaces the invalid UTF-16
    input instead of storing a shortened value. The server numbers the
    parameter within the RPC, after the procedure's own parameters, so a
    prepared statement's
    first parameter is reported as parameter 4 of `sp_prepexec`. A value the
    driver collects and converts whole instead drops the byte without a
    diagnostic, where msodbcsql drops it and warns. That covers a bound value
    with an odd length, a data-at-execution value for a fixed-length target
    such as `nchar`, and an `nvarchar` or `xml` value between two collected
    data-at-execution parameters, which the driver holds until the later one
    is in. With a collected parameter on one side only, the value is still
    streamed and rejected. The byte is also dropped from `SQL_C_WCHAR` input
    converted to `varchar` or `text`. A `json` parameter fails the closing
    `SQLParamData` with `22026` instead: the driver converts its UTF-16 to
    UTF-8 on the client, so it decodes every code unit and finds the
    incomplete one itself. An `nvarchar`, `ntext` or `xml` value is passed
    through without decoding, so the driver leaves validating it to the
    server, which rejects the incomplete unit with the errors above.
    Measured on SQL Server 2022 and 2025 LocalDB against a msodbcsql build
    with the fixes for bugs 50590 and 50982 (`SQL_DRIVER_VER` `18.07.0002`),
    which warns as described, and against 18.7.1.1 (`18.07.0001`), which
    predates them and drops the byte without the warning, as CI's reference
    18.6.2.1 also does. Pinned by
    `a_streamed_wide_value_sends_an_odd_trailing_byte` in
    `src/api/param_data.rs`,
    `transcode_wide_to_narrow_drops_an_odd_trailing_byte` in
    `src/conversion/param_convert.rs` and the e2e tests
    `CharConversionLiveTest.OddByteCountStreamedValueIsSentWhole` and
    `CharConversionLiveTest.OddByteCountCollectedWideValueIsFloored` in
    `tests/e2e/tests/param_char_conversions_test.cpp`, which assert each
    driver's result; the streamed cases run prepared and direct. Signed off
    by Theekshna Kotian (product owner) on 2026-12-31, for
    [AB#52277](https://sqlclientdrivers.visualstudio.com/mssql-rs/_workitems/edit/52277).
