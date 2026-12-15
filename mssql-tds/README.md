<!--
Rendered as the mssql-tds README on crates.io via `readme` in Cargo.toml.
Changes appear with the next crate release. Keep content user-facing and links
absolute. The docs.rs API reference is generated from Rust source separately.
-->

# mssql-tds

Low-level, async TDS client for SQL Server and Azure SQL Database, built on
Tokio. Supports query and result-set streaming, RPC, bulk copy, transactions,
TLS, and integrated authentication.

## Windows TLS compatibility

The default Schannel-direct backend selects its credential format using the
client's Windows version. Windows 10 version 1809 / Windows Server 2019 and
newer use `SCH_CREDENTIALS`, retaining TLS 1.3 negotiation where the OS supports
it. Older clients, including Windows Server 2016 (build 14393), use
`SCHANNEL_CRED` v4 with TLS 1.2 only. Both paths preserve the same certificate
validation settings, strong-crypto flags, and separate credential caches for
each validation policy. Credential acquisition failures are returned without
retrying with a different security policy.

This applies to Rust-backed Python bulk copy as well as direct Rust connections.
`Encrypt=no` can still require TLS for the login exchange, so it does not bypass
Schannel initialization.

To validate the down-level path end to end, run the client on Windows Server
2016 or an equivalent build-14393 Windows environment. A Linux SQL Server
container can supply the database, but cannot reproduce the client's Schannel
version. Unit tests exercise legacy credential acquisition on newer Windows
without changing the production OS selection.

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
