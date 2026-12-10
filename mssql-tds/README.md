<!--
Rendered as the mssql-tds README on crates.io via `readme` in Cargo.toml.
Changes appear with the next crate release. Keep content user-facing and links
absolute. The docs.rs API reference is generated from Rust source separately.
-->

# mssql-tds

Low-level, async TDS client for SQL Server and Azure SQL Database, built on
Tokio. Supports query and result-set streaming, RPC, bulk copy, transactions,
TLS, and integrated authentication.

## Quick start

These examples target version 0.4. If that version is not yet available on
crates.io, [use a source checkout](https://github.com/microsoft/mssql-rs/blob/main/mssql-tds/docs/client-guide.md#using-a-source-checkout)
instead of the registry dependency below.

```toml
[dependencies]
mssql-tds = "0.4"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Set `DB_USER` and `DB_PASSWORD` for your SQL Server, then:

```rust,no_run
use mssql_tds::connection::client_context::ClientContext;
use mssql_tds::connection::tds_client::ResultSet;
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut context = ClientContext::default();
    context.user_name = std::env::var("DB_USER")?;
    context.password = std::env::var("DB_PASSWORD")?;
    context.database = "master".into();

    let provider = TdsConnectionProvider {};
    let mut client = provider
        .create_client(context, "tcp:localhost,1433", None)
        .await?;

    client.execute("SELECT 1 AS value".into(), ()).await?;
    if client.on_rows() {
        while let Some(row) = client.next_row().await? {
            println!("{row:?}");
        }
    }
    client.close_query().await?;
    Ok(())
}
```

By default, connections use Strict encryption (TDS 8.0), which requires a
TDS-8-capable server and a trusted certificate matching the hostname.
For servers that require TDS 7.4, set
`context.encryption_options.mode = mssql_tds::core::EncryptionSetting::On`
before connecting; certificate validation remains enabled.

`execute` accepts `()` for defaults or `ExecuteOptions` for timeout,
cancellation, and other per-command settings. Use `advance()` for subsequent
results in a batch. See the [API reference](https://docs.rs/mssql-tds).

`command_is_busy()` includes unfinished streamed parameter writes, unlike
`has_open_batch()`. Draining results with `close_query()` does not complete such
a write; finish its parameters or cancel it before issuing another command.

Idle session recovery uses `connect_retry_count` as the total attempt limit
(`0` disables it); interrupted commands are never replayed. See
[recovery behavior](https://github.com/microsoft/mssql-rs/blob/main/mssql-tds/docs/connection-behavior.md#idle-session-recovery)
for eligibility, timeouts and pool maintenance.

Low-level pool implementers use `TdsClient::initialize_session` for the fixed
isolation SET and complete response drain without reconnecting. It does not
expose a recovery switch or change recovery for later application commands.

### Multiple active result sets (MARS)

Set `context.mars_enabled = true` to multiplex requests over one connection
with `[MC-SMP]`. It is off by default. `create_request()` returns an owned,
`Send` request, so several can run at once from `&TdsClient`:

```rust,no_run
use mssql_tds::connection::client_context::ClientContext;
use mssql_tds::connection::tds_client::ResultSet;
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut context = ClientContext::default();
    context.user_name = std::env::var("DB_USER")?;
    context.password = std::env::var("DB_PASSWORD")?;
    context.database = "master".into();
    context.mars_enabled = true;

    let client = TdsConnectionProvider {}
        .create_client(context, "tcp:localhost,1433", None)
        .await?;

    let mut first = client.create_request()?;
    let mut second = client.create_request()?;
    first.execute("SELECT 1 AS value".into(), ()).await?;
    second.execute("SELECT 2 AS value".into(), ()).await?;
    while let Some(row) = first.next_row().await? {
        println!("first: {row:?}");
    }
    while let Some(row) = second.next_row().await? {
        println!("second: {row:?}");
    }
    first.close_query().await?;
    second.close_query().await?;
    Ok(())
}
```

The `&mut self` methods of `TdsClient` keep working and run over a cached
session. A request dropped while it may still run is cancelled and settled, or
the connection is retired; it never leaves a session running unseen. A call
dropped mid-response is settled the same way, and the next read reports that its
results were discarded. Requests also support streamed prepared parameters and
table-valued parameter cells; use the same prepared statement and orphan slot
through the begin/end calls. A reset or another request's session recovery revokes
the requests created before it, and `is_generation_current()` reports that
without running a command. Each session gets about 512 KiB of receive credit,
and a session whose reader keeps up grows it to about 8 MiB from a
per-connection pool. A reused session keeps that growth, so a request on it can
buffer up to 8 MiB even when read slowly, and a connection buffers at most
512 KiB per active request plus the 7.5 MiB pool (at the default packet size).
See the
[MARS design](https://github.com/microsoft/mssql-rs/blob/main/docs/mars-design.md)
for the session lifecycle, flow control and transaction rules, and the
[MARS customer guide](https://github.com/microsoft/mssql-rs/blob/main/docs/mars-customer-guide.md)
for when to turn MARS on and what it costs.

## Feature flags

| Feature | Default | Purpose |
|---|---|---|
| `integrated-auth` | On | Enables `sspi` (Windows) and `gssapi` (Unix Kerberos). |
| `tls-schannel-direct-on-windows` | On | Enables `tls-schannel-direct` for Windows Schannel TLS. |
| `tls-network-framework-on-macos` | On | Enables `tls-network-framework` for macOS Strict TCP connections. |
| `azure-authentication` | Off | Ready-made Azure authentication token factories (service principal, managed identity, integrated, and interactive on Windows) in `security::azure_authentication`. |

Set `default-features = false` to omit integrated authentication and use
`native-tls` on all platforms. Individual auth and TLS features can be enabled
separately. Linux builds require OpenSSL development libraries; Unix integrated
authentication loads GSSAPI at runtime.

`azure-authentication` adds the Azure SDK and its dependencies, so it is opt-in.
Enabling it registers nothing and starts no authentication: the application
picks a factory for each connection and inserts it into
`ClientContext::auth_method_map`. See the
[`azure_authentication` module source and docs](https://github.com/microsoft/mssql-rs/blob/main/mssql-tds/src/security/azure_authentication/mod.rs)
for an example. You can still
supply your own `EntraIdTokenFactory` instead.

The default Network.framework feature requires a macOS deployment target of
10.15 or later. For x86_64 macOS builds, set `MACOSX_DEPLOYMENT_TARGET=10.15`
(or later) for the entire build; lower targets fail at build time.
Apple Silicon's default deployment target already meets this requirement.
Disabling `tls-network-framework` removes this added minimum.

## Documentation

- [API reference](https://docs.rs/mssql-tds) for public types and methods.
- [Client guide](https://github.com/microsoft/mssql-rs/blob/main/mssql-tds/docs/client-guide.md)
  for request timeouts, response cleanup, vectors, and LOB parameters.
- [Connection and decoding behavior](https://github.com/microsoft/mssql-rs/blob/main/mssql-tds/docs/connection-behavior.md)
  for connection policy, TLS, macOS connection disposal,
  DNS caching, encoding, and runtime details.

## License

MIT
