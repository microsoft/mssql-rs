# mssql-rs

Microsoft Rust Driver for SQL Server with a Tiberius-style API, built on [`mssql-tds`](https://crates.io/crates/mssql-tds).

This crate is based on [saurabh500/mssql-tiberius-bridge](https://github.com/saurabh500/mssql-tiberius-bridge/tree/d805ab9295ea8080f4c62e4bcebab0f6b4aad998), distributed under the MIT license.

## Why?

[tiberius](https://github.com/prisma/tiberius) is the most popular Rust TDS driver, but it's community-maintained. Microsoft's `mssql-tds` is the official, supported implementation — but it has a different API surface.

**mssql-rs** gives you the tiberius API you know on top of the mssql-tds engine:

- `row.get::<T, _>("column_name")` — named and indexed column access
- `stream.into_first_result()` — collect results into `Vec<Row>`
- `stream.into_row_stream()` — `Stream<Item = Result<Row>>` over a buffered `QueryResult` (rows pre-buffered)
- `client.query_streamed(sql, params)` / `simple_query_streamed(sql)` — true wire-level row streaming for memory-bounded large result sets
- `client.ping()` — cached connection-health check without SQL or network I/O
- `client.reset_session()` — native TDS session reset with `READ COMMITTED` isolation
- `conn.query(sql, &[&param])` — positional `@P1, @P2` parameters
- `Config::new().host().port().trust_cert()` — fluent builder
- `Config::trust_cert_ca("server.pem")` — pin the server's leaf certificate
- `AuthMethod::aad_token(jwt)` — Microsoft Entra ID / AAD federated auth
- deadpool connection pooling with native session reset and validation before reuse

## Quick Start

Requires Rust 1.95 or newer and uses edition 2024.

Add the driver and Tokio to your Cargo dependencies:

```sh
cargo add mssql-rs
cargo add tokio --features macros,rt-multi-thread
```

```rust
use mssql_rs::{Config, AuthMethod, Client};

#[tokio::main]
async fn main() -> mssql_rs::Result<()> {
    let mut cfg = Config::new();
    cfg.host("localhost")
       .port(1433)
       .database("master")
       .authentication(AuthMethod::sql_server("sa", std::env::var("SQL_PASSWORD").expect("set SQL_PASSWORD")))
       .trust_cert();

    let mut client = Client::connect(&cfg).await?;

    let rows = client
        .simple_query("SELECT name FROM sys.databases")
        .await?
        .into_first_result();

    for row in rows {
        let name: String = row.get("name").unwrap();
        println!("{name}");
    }
    Ok(())
}
```

The example trusts the server certificate for local development. Remove
`trust_cert()` and use a trusted certificate for production.
`Debug` output for `Config` and `AuthMethod` redacts passwords and access tokens.

## Migration from tiberius

| tiberius | mssql-rs |
|----------|----------------------|
| `tiberius::Config` | `Config` (same fluent API) |
| `tiberius::Client` | `Client` |
| `Client::connect(config, tcp)` | `Client::connect(&config)` (handles TCP internally) |
| `conn.simple_query(sql)` | `client.simple_query(sql)` |
| `conn.query(sql, &[&p1])` | `client.query(sql, &[&p1])` |
| cached connection-health check (no round trip) | `client.ping()` |
| connection-pool session cleanup | `client.reset_session()` (the default `TdsManager` recycling policy) |
| `stream.into_first_result()` | `.into_first_result()` |
| `row.get::<&str, _>("col")` | `row.get::<&str, _>("col")` |
| `tiberius::AuthMethod::sql_server` | `AuthMethod::sql_server` |

Parameter conversion is fallible: `ToSql::to_sql`, `IntoSql::into_sql`,
`Query::bind`, `IntoRow::into_row`, and `query::build_params` return `Result`. Dates outside SQL
Server's supported range return `Error::Conversion` instead of panicking;
offset datetimes require valid UTC and local dates and whole-minute offsets within ±14 hours. See the
[data API compatibility guide](https://github.com/microsoft/mssql-rs/blob/main/mssql-rs/docs/data-api-compatibility.md)
for details.

### Transactions

Use explicit begin, commit, and rollback methods on the same client. The example
requires a client with no active transaction so it owns the outer transaction.
If a transaction is already active, a commit only decrements the nesting count,
and a rollback can undo the caller's earlier work.

```rust
use mssql_rs::{Client, IsolationLevel, Result};

async fn add_item(client: &mut Client, id: i32) -> Result<()> {
    client
        .begin_transaction_with_isolation(IsolationLevel::ReadCommitted)
        .await?;
    match client.execute("INSERT INTO items (id) VALUES (@P1)", &[&id]).await {
        Ok(_) => client.commit_transaction().await,
        Err(error) => {
            if let Err(rollback_error) = client.rollback_transaction().await {
                eprintln!("Rollback failed: {rollback_error}");
            }
            Err(error)
        }
    }
}
```

`begin_transaction()` leaves the session isolation unchanged (normally `READ COMMITTED`
on a new connection). An explicitly requested level remains in effect for the
session after commit or rollback. Each transaction method drains unread query
results first and returns any drain error without sending the request. There is no
transaction guard or automatic rollback. SQL Server may already have ended the
transaction after a statement error; report a rollback failure separately so it
doesn't replace the original error. If an in-flight call is dropped,
discard the connection; SQL Server may already have acted on the request.

`save_transaction(name)` creates a savepoint in the current transaction. Names
must be nonempty and at most 32 UTF-16 code units.
See the [savepoint notes](https://github.com/microsoft/mssql-rs/blob/main/mssql-rs/docs/data-api-compatibility.md#savepoints).

### Pooling behavior change

`TdsManager::new` and `TdsManager::create_pool` now reset reused sessions using
`mssql-tds`'s native `RESETCONNECTION` flag, restore `READ COMMITTED` isolation,
and validate the response. Temporary tables, changed session settings, open
transactions, and prepared handles no longer carry over to the next borrower.
Prepare and close statements within one checkout. Finish transactions before
returning a connection: recycling runs at the next checkout, not at check-in.
Transparent connection recovery also invalidates prepared handles; prepare
them again on the recovered connection.

For intentional legacy session reuse, build a pool with
`TdsManager::new(config).with_recycling_method(RecyclingMethod::Ping)`.
`Ping` now uses the driver's cached `is_connection_dead()` status instead of
`SELECT 1`: it performs no I/O and leaves outstanding results untouched.
Success means "not known dead," not verified server responsiveness; an idle
connection failure may only be detected by the next operation.
See [connection pooling](https://github.com/microsoft/mssql-rs/blob/main/mssql-rs/docs/connection-examples.md#connection-pooling) for
examples and timeout configuration. `deadpool` still owns capacity and checkout;
`mssql-tds` provides the native reset and health primitives.

### Bulk column mappings

Explicit bulk mappings must use consecutive source ordinals starting at zero in
destination column order. Streaming rows cannot reorder or skip source values,
and source-name mappings are unsupported; unsupported mappings return an error.
Arrow batch iterators are consumed lazily, without buffering a wrapper per row.
Arrow and compatibility bulk rows use the destination temporal and decimal
scales. Arrow decimal scale reductions round half away from zero; compatibility
bulk rows still require exact rescaling. Both reject destination precision
overflow, including a rounding carry.

## Cancellation and timeouts

Dropping an in-flight driver operation with `tokio::time::timeout`, `select!`,
or task cancellation marks the connection dead. Later driver operations fail
immediately with `Error::Tds(mssql_tds::error::Error::ConnectionClosed(...))`.
Check `client.is_connection_dead()` without I/O, then drop the client and
reconnect. The pool rejects dead clients before reset or ping and replaces them
on checkout.

Wire streams remain reusable when dropped between fully yielded rows; dropping
a stream while its I/O is pending marks the connection dead. Cancelling only
`stream.next()` on the `Stream`-based APIs retains the internal future if you keep
the stream and resume it.
Unpolled futures, unused bulk builders, and buffered result streams do not poison
the connection. Completed SQL errors retain the native driver's liveness outcome.
A failed or cancelled session reset always retires the connection.

Cancellation does not guarantee that SQL stopped executing or rolled back, so
do not automatically retry writes. Native cooperative cancellation requires
polling through cleanup; an external timeout that drops the operation is different.
Direct calls through `inner_mut()` bypass the driver's guards: after abandoning
native I/O, mark the native client dead and discard it instead of returning it
to a pool as healthy. See the `Client` rustdoc for the full contract.

### Raw batch streaming

`Client::simple_query_batch` streams rowsets and affected-row counts from a single
raw SQL execution. Empty rowsets still emit start and end events.
`NoRows { rows_affected: None }` means the server did not report a count, not
that it affected zero rows. `ResultSetEnd { row_count }` carries the optional
DONE count for a rowset, which can be a SELECT row total.

```rust
use mssql_rs::{BatchItem, ExecuteOptions};

let mut batch = client.simple_query_batch(sql, ExecuteOptions::new().timeout_secs(30));
let mut rows_seen = 0;
while let Some(item) = batch.next_item().await? {
    match item {
        BatchItem::Row(_row) => {
            rows_seen += 1;
            if rows_seen == 100 {
                batch.cancel(5).await?;
                break;
            }
        }
        BatchItem::NoRows { rows_affected } => println!("Affected rows: {rows_affected:?}"),
        _ => {}
    }
}
```

The request timeout and the ATTENTION cleanup timeout are separate. Await
`cancel` to stop reading and settle the connection; dropping the batch between
reads does not send ATTENTION. Cancellation does not roll back SQL effects.
Rows are decoded one at a time, so a caller can cap how much it retains, but a
single large row is materialized before it is delivered.

## Text decoding and memory

A row keeps text columns (Unicode and code-page `VARCHAR`/`NVARCHAR`, UTF-8,
XML and JSON) as received from the wire and does not transcode them when it is
built, so rows whose text is never read pay no decoding cost. The first
`&str` read of a text column (`get::<&str, _>`/`try_get` and their `_ci`
variants, a custom `FromSql` that borrows decoded text, or a `serde` field that
deserializes a string) decodes every text column of that row to UTF-8 into a
cache of two allocations (one shared `String` and one range table), however
many text columns the row has. Owned `String` and `serde_json::Value` reads
decode only their own column, serde skips fields it does not deserialize, and
none of them build the cache. Reading non-text columns natively, or
`raw_value`, never decodes.

`cells()` and `try_get_compat` are different: they convert the whole row to
owned compat values (decoding each text column once into its value, and
reusing the cache only if it already exists), even when only an integer is
read. After a first `&str` read, a row holds both the wire bytes and the UTF-8
text.

## Spatial values

`geography` and `geometry` columns can be read directly in buffered or streamed
queries as `Vec<u8>` (owned) or `&[u8]` (borrowed). SQL `NULL` returns `None`.
Their column types are `ColumnType::Geography` and `ColumnType::Geometry`;
other CLR user-defined types report `ColumnType::Udt`.

```rust
use mssql_rs::ColumnType;

let rows = client
    .simple_query("SELECT geography::Point(47.6, -122.3, 4326) AS location")
    .await?
    .into_first_result();
assert_eq!(rows[0].columns()[0].column_type(), ColumnType::Geography);
let bytes: &[u8] = rows[0].get("location").unwrap();
```

These are SQL Server's native serialized bytes (equivalent to `.Serialize()`),
including the SRID, **not OGC Well-Known Binary (WKB)**. Use `.STAsBinary()` in
SQL when you need WKB instead. `Row::raw_value()` continues to return
`ColumnValues::Bytes`; no new value enum or spatial parser is required.
Point/LineString/Polygon parsing, `geo` integration, and native spatial parameter
binding are not provided. Existing byte parameters remain `varbinary`.

## Runtime requirements

The driver uses `mssql-tds` and its platform TLS backend. Linux builds require
OpenSSL development libraries, and dynamically linked binaries need compatible
OpenSSL libraries at runtime. Integrated authentication also loads a system
security library at runtime.

By default, the driver enables `mssql-tds`'s default features, including its
platform TLS backends. Disabling the driver's default features opts out unless
another dependency enables them.

### SQL authentication (`AuthMethod::sql_server`)

Requires the platform TLS dependencies and a working TCP stack.

### AAD token authentication (`AuthMethod::aad_token`)

Requires the platform TLS dependencies. Supply the JWT yourself, typically via
`azure_identity` or MSAL.

### Challenge-time token authentication (`AuthMethod::token_provider`)

Implement `mssql_rs::TokenProvider` with `#[async_trait::async_trait]`
and pass your provider to `cfg.authentication(AuthMethod::token_provider(provider))`.
`Client::connect` calls `acquire_token` only after receiving a FedAuthInfo
challenge, passing the server's SPN and STS URL plus the configured credential
flow. Check the SPN against your expected audience, and validate the STS URL if
your credential implementation uses it, before acquiring a token. Return a
`TokenProviderError::Rejected` error to abort login without retrying or sending a
token. `Transient` errors are retried according to `connect_retry_count`, and
`Cancelled` stops without retrying. Retries apply before a server redirect;
after routing, a failure on the target endpoint is terminal. Return the JWT as
a Rust string. Keep TLS certificate validation enabled in production.

### Connection timeouts and retries

To set separate network and login budgets, use
`cfg.connect_timeout(5).login_timeout(Some(20))`. The first value limits each
TCP connect attempt; the second bounds connection attempts, retries, TLS and
authentication, including token acquisition. It does not interrupt SQL Browser
instance discovery or LocalDB startup. Both timeouts default to 15 seconds.
`connect_timeout(0)` restores the
per-attempt default without changing the login deadline. `login_timeout(None)`
restores the default login deadline; `login_timeout(Some(0))` disables only
that deadline. `connect_retry_interval` sets a delay of 1–60 seconds between
retries. `connect_retry_count` accepts 0–255 and controls both initial login
retries and recovery after an idle connection failure; setting it to `0`
disables both. Invalid retry values fail before network access begins.

### Integrated authentication (`AuthMethod::Integrated`) — Linux / macOS

Uses Kerberos via `libgssapi_krb5`, loaded at **runtime** with `dlopen`. The library is **not** linked at build time; binaries build without it, but calling `Client::connect` with `Integrated` auth will fail at runtime if it's missing.

| OS | Package | Library file searched |
|---|---|---|
| Debian / Ubuntu | `libgssapi-krb5-2` (usually preinstalled; install via `apt-get install libgssapi-krb5-2`) | `libgssapi_krb5.so.2` |
| RHEL / Fedora / Rocky | `krb5-libs` | `libgssapi_krb5.so.2` |
| Alpine | `krb5-libs` (`apk add krb5-libs`) | `libgssapi_krb5.so.2` |
| Arch | `krb5` | `libgssapi_krb5.so.2` |
| macOS | Bundled with the OS (Heimdal) | `libgssapi_krb5.dylib` / `/usr/lib/libgssapi_krb5.dylib` |

**Distroless / scratch images:** must add the libgssapi-krb5 shared object explicitly, or use a base image that includes it. `gcr.io/distroless/cc-debian12` does **not** include it.

In addition to the library, integrated auth needs:

- A valid Kerberos ticket-granting ticket. Run `kinit user@REALM` (or use a keytab) before connecting.
- A correctly configured `/etc/krb5.conf` pointing at your KDC.
- Network reachability to the KDC (typically port 88) and a SPN registered for the SQL Server service principal.

### Integrated authentication (`AuthMethod::Integrated`) — Windows

Uses SSPI via `secur32.dll`, which is part of every supported Windows install. **No extra packages required.** The Windows account running the process must be a domain account (or have cached domain credentials) for Kerberos/NTLM to succeed.

### TLS

`mssql-tds` uses `native-tls`, which on Linux requires OpenSSL at runtime (already a dep of nearly every Linux distro and most container base images). Alpine needs `apk add openssl ca-certificates`.

## Development

`Cargo.toml` enables the Clippy lints listed in the
[`microsoft/mssql-rs` workspace manifest](https://github.com/microsoft/mssql-rs/blob/main/Cargo.toml),
including its commented-out lints. CI treats warnings as errors across all
targets and features, including benchmarks:

```sh
cargo clippy --all-targets --all-features -- -D warnings
```

## License

MIT
