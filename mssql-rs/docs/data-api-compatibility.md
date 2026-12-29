# Tiberius public data API compatibility

`mssql-rs` provides Tiberius-style data APIs alongside its native query and
result APIs. This comparison covers data operations, not connection construction
or connection management.

The reference is [saurabh500/tiberius at commit `e01b6a4`](https://github.com/saurabh500/tiberius/commit/e01b6a433ff97f91afb3db75852eab879f2927b2)
(baseline `c1d2e741ee6fe0935091826d91fb5886b6a4082a`), specifically
`DATA_API_COVERAGE.md`, `tests/data_api.rs`, `tests/query.rs`, and
`tests/bulk.rs`. The `TRACEABILITY` matrix in `tests/data_api_compat.rs` records
40 scenarios from that reference:

| Status | Scenarios |
|---|---:|
| Passes with the unchanged Tiberius-facing call | 10 |
| Passes with an adapted driver call | 27 |
| Compile/API gap | 1 |
| Behavioral gap | 0 |
| Intentional improvement | 2 |

These counts cover the selected scenarios, not the entire Tiberius API. The
intentional improvements are recoverable out-of-range numeric `try_get` access
and preservation of empty result sets that the pinned Tiberius implementation
can drop.

The recorded API gap is Tiberius's schema-bearing `XmlData` wrapper.
`ColumnData::Xml` preserves raw XML values for row iteration and parameter
encoding, and the native string conversion can read XML. The compatibility
`FromSql` and `FromSqlOwned` traits do not provide an `XmlData` conversion.

## Query streams and results

`Client::query_compat` and `Client::simple_query_compat` return a `QueryStream`
of `QueryItem::Metadata` and `QueryItem::Row` values. Metadata exposes columns
and a zero-based result index; rows expose their result index as well.
`into_row_stream` yields rows across result sets, while `into_results`,
`into_first_result`, and `into_row` collect results asynchronously.
`into_results` preserves empty middle and trailing result sets, and
`into_first_result` drains later results before returning.

An error encountered while `QueryStream::columns()` looks ahead is returned
once and consumed; subsequent stream polling does not repeat it.

The native `Client::query` and `Client::simple_query` methods return buffered
results. `query_streamed` and `simple_query_streamed` provide row-only streams.

## Transactions

The transaction reference is [prisma/tiberius `35605c90` (v0.13.0 plus four commits)](https://github.com/prisma/tiberius/commit/35605c90adb38cc107d35c3432fd2643d9d6e1e6),
separate from the data API scenarios above. The five matching methods and
`rollback_to_savepoint` take `&mut self` and return an async `Result<()>` using each crate's own error type.

| Tiberius source | mssql-rs |
| --- | --- |
| [`Client::begin_transaction()`](https://github.com/prisma/tiberius/blob/35605c90adb38cc107d35c3432fd2643d9d6e1e6/src/client.rs#L773-L792) | Same method; both pass `Unspecified` to keep the current session isolation. |
| [`Client::begin_transaction_with_isolation(level)`](https://github.com/prisma/tiberius/blob/35605c90adb38cc107d35c3432fd2643d9d6e1e6/src/client.rs#L794-L811) | Same method; takes `mssql_rs::IsolationLevel`, a separate, non-exhaustive enum with the same [six named variants](https://github.com/prisma/tiberius/blob/35605c90adb38cc107d35c3432fd2643d9d6e1e6/src/tds/codec/transaction_manager.rs#L27-L45). |
| [`Client::commit_transaction()`](https://github.com/prisma/tiberius/blob/35605c90adb38cc107d35c3432fd2643d9d6e1e6/src/client.rs#L813-L825) | Same method; commits using SQL Server's semantics without opening another transaction. |
| [`Client::rollback_transaction()`](https://github.com/prisma/tiberius/blob/35605c90adb38cc107d35c3432fd2643d9d6e1e6/src/client.rs#L827-L839) | Same method; rolls back without opening another transaction. |
| [`Client::save_transaction(name)`](https://github.com/prisma/tiberius/blob/35605c90adb38cc107d35c3432fd2643d9d6e1e6/src/client.rs#L841-L857) | Same call shape (`impl Into<Cow<str>>`); rejects an empty name or one over 32 UTF-16 code units before any I/O. |
| T-SQL `ROLLBACK TRANSACTION <name>` | Intentional improvement: `Client::rollback_to_savepoint(name)` sends the name in a Transaction Manager request instead of interpolated SQL. |

All six methods drain unread results before sending the transaction request,
matching [Tiberius's `flush_stream` call](https://github.com/prisma/tiberius/blob/35605c90adb38cc107d35c3432fd2643d9d6e1e6/src/client.rs#L859-L868).
The error behavior differs: [Tiberius discards unread packet payloads](https://github.com/prisma/tiberius/blob/35605c90adb38cc107d35c3432fd2643d9d6e1e6/src/client/connection.rs#L471-L512)
without interpreting their SQL diagnostics. `mssql-rs` returns an unread SQL
error from the previous statement without sending the transaction request.
If the session survives that drain failure, any transaction still active
after the previous statement remains open. This is not a server rejection of
the new request. A fatal SQL error (severity 20 or higher) retires the
connection; check `Client::is_connection_dead()` before reusing it.

A level set by `begin_transaction_with_isolation` remains in effect on the
SQL Server session after commit or rollback; `reset_session()` restores `READ COMMITTED`.
Server and native errors keep their existing liveness classification. There is
no built-in transaction deadline. An external timeout that drops an in-flight call
retires the connection without retrying; the transaction outcome may be unknown.
The API does not add transaction guards or nesting abstractions:
a second begin increments SQL Server's `@@TRANCOUNT`. Each commit decrements
it, committing the work only when it reaches zero; one rollback undoes all levels.

### Savepoints

Savepoint names are sent as protocol data, so quotes, brackets, and semicolons
need no escaping. Name matching, reuse, and the error outside a transaction are
described in the rustdoc for
[`Client::save_transaction`](https://github.com/microsoft/mssql-rs/blob/main/mssql-rs/src/client.rs).
Undo work after a savepoint with
[`Client::rollback_to_savepoint`](https://github.com/microsoft/mssql-rs/blob/main/mssql-rs/src/client.rs).
A rollback reaches the latest savepoint with that name and keeps the
transaction open for more work, commit, or full rollback. It also removes that
savepoint and any created after it: rolling back to the same name again
reaches an earlier savepoint with that name, or returns 6401 if none remains.
If the name also matches the enclosing transaction, the rollback after the
last such savepoint undoes the whole transaction instead, which is reported as
described below.

SQL Server also accepts the enclosing transaction's name (from
`BEGIN TRANSACTION name`) in a rollback request and, when no savepoint with
that name remains, rolls back the whole transaction. MS-TDS 2.2.6.9 has no
savepoint-only flag that would prevent this.
`rollback_to_savepoint` reports it as an
`Error::Tds(UsageError)` when a transaction was active before the call and
none is active after it. The rollback has already happened at that point, and
the connection remains usable. An empty name, which SQL Server treats as a full
rollback, is rejected without being sent. Outside a transaction, SQL Server
returns error 628 for a save and 3903 for a rollback. An unknown savepoint,
including a case mismatch on a case-sensitive database, returns 6401. With the
default `XACT_ABORT OFF` the transaction stays active; with `XACT_ABORT ON`,
SQL Server rolls back the entire transaction and the method still returns the
6401 error, so check `@@TRANCOUNT` before continuing.

When `client` has no active transaction, this example commits only id 1. Inside
an outer transaction, the commit only decrements `@@TRANCOUNT`, so id 1 stays
uncommitted until the outer transaction commits.

```rust
async fn keep_first(client: &mut mssql_rs::Client) -> mssql_rs::Result<()> {
    client.begin_transaction().await?;
    client.execute("INSERT INTO items (id) VALUES (1)", &[]).await?;
    client.save_transaction("before_second").await?;
    client.execute("INSERT INTO items (id) VALUES (2)", &[]).await?;
    client.rollback_to_savepoint("before_second").await?;
    client.commit_transaction().await
}
```

## Conversions and rows

`ColumnData`, `FromSqlOwned`, and `IntoSql` are available at the crate root and
under `compat`. The `compat::FromSql` and `compat::ToSql` traits provide
Tiberius-shaped conversions without changing the native root traits.

`compat::FromSql` returns `Result<Option<T>>`: a target-compatible typed SQL
NULL is `Ok(None)`, while an incompatible value is `Error::Conversion`.
`Row::try_get_compat` uses this error channel for buffered and streamed rows.
Native `Row::get` and `Row::try_get` represent either NULL or a type mismatch
as `None`; missing columns still produce an error from `try_get` and a panic
from `get`.

`Row::cells()` and consuming row iteration expose compatibility `ColumnData`
in column order. The representation is created on first compatibility access,
so native-only row access does not pay for it. Borrowed strings and byte slices
remain borrowed through `IntoSql`.

Unlike Tiberius's infallible parameter conversion, native `ToSql::to_sql`,
`compat::ToSql::to_sql`, `IntoSql::into_sql`, `Query::bind`, and
`IntoRow::into_row` return `Result`, as does native `query::build_params`.
Propagate their errors with `?`.
Dates outside 0001-01-01 through 9999-12-31 return `Error::Conversion`;
Chrono leap-second values also return `Error::Conversion` because SQL Server
time types cannot represent them. Offset datetime conversions check both UTC and local dates and require whole-minute
offsets within ±14 hours. Failed parameter conversion
does not start a query or invalidate the connection.

Conversions cover primitives, strings and bytes, UUID, `rust_decimal`,
`chrono`, and the `time` and `jiff` types when their features are enabled.
Native vector, variant, and table parameters use `ColumnData::Native` rather
than a Tiberius-equivalent representation.
An absent `Option<serde_json::Value>` binds as a nullable string, like JSON
`null`; use `ColumnData::Json` explicitly to request SQL Server's native JSON type.
Unsigned JSON integers above `i64::MAX` bind as exact `NUMERIC(20,0)` values.
SQL decimal values that cannot be represented exactly by `rust_decimal::Decimal`
are not rounded during extraction.

`BigVarBin` identifies TDS `BigVarBinary` columns, including `varbinary(max)`.
`Column::char_length()` returns `None` for `varchar(max)` and `nvarchar(max)`;
`byte_length()` continues to expose the TDS wire-length sentinel.

## Dynamic queries and affected rows

`Query`, also available as `compat::Query`, accepts borrowed or owned SQL.
`bind` appends parameters in `@P1`, `@P2`, ... order and preserves typed NULLs.
Calling `query` or `execute` consumes the builder and uses the driver's
parameter and execution paths.

`ExecuteResult::rows_affected()` borrows the per-statement counts in order,
including zero-row entries. The counts can also be consumed through
`IntoIterator` or summed with `total()`.

## Bulk inserts

`TokenRow` and `IntoRow` support scalar values and tuples of two through ten
values. Awaiting a `BulkInsert` builder creates a compatibility request whose
`send` method retains rows until `finalize`. Finalization performs one native
bulk operation and returns an `ExecuteResult` containing the client-side row
count, including `[0]` for an empty load.

Rows with inconsistent widths are rejected by `send` without changing the
request. Schema-dependent width, type, and length checks happen during
`finalize`; recognized input failures surface as `Error::BulkInput`. Dropping
the request before finalization sends no rows and leaves the connection usable.
Compatibility and Arrow bulk values must match the destination's wire type;
incompatible scalar types return a TDS type-conversion error rather than being
reinterpreted. Narrower integers are widened to the destination integer type.
SQL `NULL`, `sql_variant`, and string, binary, and decimal wire-compatible
types remain supported.
For large inputs, the native `BulkInsert::send` accepts an iterator and streams
rows instead of retaining the compatibility request's entire input.

## Compatibility tests

`tests/data_api_compat.rs` maps the reference scenarios to test evidence, and
`tests/data_api_compile.rs` checks the fixtures in `tests/pass/data_api_*.rs`.
Live cases use the shared SQL Server test configuration and skip when no
password is configured.
