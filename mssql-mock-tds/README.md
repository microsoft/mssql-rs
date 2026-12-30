<!--
Rendered as the mssql-mock-tds README on crates.io (auto-detected by Cargo).
Changes appear with the next crate release. Keep content user-facing and links
absolute. The docs.rs API reference is generated from Rust source separately.
-->

# mssql-mock-tds

A mock TDS server, available as a Rust library and CLI, for testing SQL Server
clients without a SQL Server instance. Returns configured TDS responses; it does
not execute SQL or validate database semantics. Use only in test environments,
not as a database or authentication service.

## Features

- **Connection setup:** PreLogin and Login7, with database, collation
  (`SQL_Latin1_General_CP1_CI_AS` by default), and 4096-byte packet-size
  ENVCHANGE responses.
- **TLS:** TLS 1.2 for PreLogin-wrapped TDS 7.4; strict TDS 8.0 uses the
  host's supported TLS versions. SQL Server requires
  [TDS 8.0 for TLS 1.3](https://learn.microsoft.com/en-us/sql/relational-databases/security/networking/tls-1-3).
- **Authentication testing:** username/password and FedAuth login flows,
  including received-token inspection; credentials are not validated.
- **Custom results:** register query responses with column metadata and rows.
- **Prepared execution:** `sp_prepexec` of a registered query returns an
  `@handle` that `sp_execute` runs and `sp_unprepare` frees, on any session of
  the connection.
- **Data types:** `tinyint`, `smallint`, `int`, `bigint`, `nvarchar`, and chunked
  `nvarchar(max)`, `varchar(max)`, and `varbinary(max)` values, including NULLs.
- **Fault injection:** response delays, informational messages, errors, and
  raw data-classification tokens through the library API.
- **MARS:** concurrent SMP sessions, flow control, cancellation, and
  configurable frame splitting or stalls. Each connection records its SMP
  `SYN` windows, client `ACK`s, per-session TDS packet log (type, status
  bits, ALL_HEADERS transaction descriptor), and RPC calls by `ProcID` and
  handle. A client that breaks an MC-SMP receive rule the spec makes
  mandatory (such as an unknown SID, a regressed WNDW, or a SEQNUM out of
  sequence or beyond the advertised window, on any packet type), sends an
  ATTENTION in the middle of a request message instead of ending it with
  EOM | IGNORE (MS-TDS 2.2.1.7), or sends an unknown or malformed packet is
  disconnected, and the violation is recorded. An ATTENTION after a complete
  request cancels it and is acknowledged, and the connection stays open.
  Deviations a server may tolerate, such as a SYN SEQNUM other than 0, a FIN
  SEQNUM other than the last DATA's, a TDS Status that breaks MS-TDS 2.2.3.1.2
  (IGNORE without EOM, both reset bits, a reset bit outside the first packet of
  a batch, RPC or transaction manager request), an ATTENTION that carries data
  (MS-TDS 2.2.3.1.1), or a request body that breaks MS-TDS 2.2.5.3, 2.2.6.7 or
  2.2.6.9 (a malformed ALL_HEADERS or header, a missing, repeated or undefined
  header, a SQLText of an odd byte count, or a missing or undefined
  RequestType), are recorded without disconnecting. A request with a Trace
  Activity header below TDS 7.4 is also rejected with an error, as MS-TDS
  2.2.5.3.3 requires.
- **Redirection:** plain and enhanced login routing through the library API.
- **Test lifecycle:** concurrent connections, connection inspection, and
  shutdown signalling.

## CLI

```sh
cargo install mssql-mock-tds --locked
mssql-mock-tds --port 1433
```

The default listener is `127.0.0.1:1433`, without TLS. For TLS, supply a
certificate and key:

```sh
mssql-mock-tds --tls-mode optional --cert cert.pem --key key.pem
```

Use `--tls-mode strict` for TDS 8.0, or `--pfx identity.pfx` and
`--pfx-password` instead of PEM files. Windows requires PKCS#12 (`--pfx`).
Run `mssql-mock-tds --help` for all options.

### CLI options

| Option | Purpose | Default |
|---|---|---|
| `-H, --host <HOST>` | Listener address | `127.0.0.1` |
| `-p, --port <PORT>` | Listener port; `0` selects an available port | `1433` |
| `-m, --tls-mode <TLS_MODE>` | `none`, `optional` (TDS 7.4), or `strict` (TDS 8.0) | `none` |
| `-c, --cert <CERT>` | PEM certificate; requires `--key`, non-Windows only | Unset |
| `-k, --key <KEY>` | PEM private key; requires `--cert`, non-Windows only | Unset |
| `--pfx <PFX>` | PKCS#12 identity instead of PEM files; takes precedence if both are supplied | Unset |
| `--pfx-password <PFX_PASSWORD>` | PKCS#12 password | Empty string |
| `--redirect-host <REDIRECT_HOST>` | Login redirection target (without TLS only) | Unset |
| `--redirect-port <REDIRECT_PORT>` | Target port when `--redirect-host` is set | `1433` |
| `-v, --verbose...` | `-v` for debug logging, `-vv` for trace | Info |
| `-h, --help` | Show help | - |

TLS modes require either `--pfx` or both `--cert` and `--key`. The CLI ignores
redirection options in TLS modes. `RUST_LOG`, when set to a valid filter,
overrides the verbosity flags.

## Library

These examples target version 0.4 of both the mock and TDS client. If that version
is not yet available on crates.io,
[use a source checkout](https://github.com/microsoft/mssql-rs/blob/main/mssql-tds/docs/client-guide.md#using-a-source-checkout)
instead of registry dependencies.

Add these dependencies:

```toml
[dependencies]
mssql-mock-tds = "0.4"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

### Custom query responses

Bind an ephemeral port and register a response before starting the server:

```rust,no_run
use mssql_mock_tds::{
    ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, SqlDataType,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = MockTdsServer::new("127.0.0.1:0").await?;
    server.query_registry().lock().await.register(
        "SELECT id FROM example",
        QueryResponse::new(
            vec![ColumnDefinition::new("id", SqlDataType::Int)],
            vec![Row::new(vec![ColumnValue::Int(42)])],
        ),
    );
    println!("Connect your test client to {}", server.local_addr());
    server.run().await?;
    Ok(())
}
```

The registry includes `SELECT 1` and `SELECT CAST(1 AS BIGINT), 2, 3` by default.
Registering the same query again replaces its response.

Use `QueryResponse::with_delay` with `TM_BEGIN_DELAY_KEY`, `TM_COMMIT_DELAY_KEY`,
or `TM_ROLLBACK_DELAY_KEY` to delay transaction responses.
`TM_BEGIN_COMPLETION_DELAY_KEY` sends a BEGIN's transaction `ENVCHANGE` at once
and holds back its DONE, so a timeout or cancellation lands after the
transaction began. `TM_COMMIT_ERROR_KEY` makes a commit fail with error 3902,
and the `info_tokens` of a response registered under `TM_INFO_KEY` precede
every transaction response. `ATTENTION_DELAY_KEY`
delays cancellation acknowledgements, including those interrupting a delayed
query, so tests can exercise unresponsive-peer cleanup.

### Supported data types

| SQL type | `SqlDataType` | `ColumnValue` payload |
|---|---|---|
| Integer types | `TinyInt`, `SmallInt`, `Int`, `BigInt` | Corresponding variant with `u8`, `i16`, `i32`, or `i64` |
| `nvarchar` | `NVarChar` | `NVarChar(String)` |
| `nvarchar(max)` | `NVarCharMax` | `NVarCharMax(Vec<Vec<u16>>)`; raw UTF-16 chunks |
| `varchar(max)` | `VarCharMax` | `VarCharMax(Vec<Vec<u8>>)`; bytes in the column's collation |
| `varbinary(max)` | `VarBinaryMax` | `VarBinaryMax(Vec<Vec<u8>>)`; opaque bytes |

Use `ColumnValue::Null` for integer NULLs and `NVarCharMaxNull` for
`nvarchar(max)` NULLs. Other string/binary NULL variants are not exposed.
Match row values to column definitions; the mock serializes fixtures rather
than validating their schema. PLP chunks must be nonempty; an empty chunk list
represents an empty value.

### Testing with TdsClient and controlled shutdown

`QueryRegistry::set_json_ack(Some(vec![1]))` enables the JSON login
acknowledgement for subsequent connections. `None` (the default) omits it;
`Some(vec![0])` declines support. Other payloads can exercise invalid
acknowledgements. The mock sends this only when LOGIN7 requested JSON.

`QueryRegistry::set_login_collation(bytes)` changes the database collation that
subsequent logins report, for example a case-sensitive collation. It takes five
TDS collation bytes and defaults to `protocol::DEFAULT_COLLATION`
(`SQL_Latin1_General_CP1_CI_AS`).

For this example, also add `mssql-tds = "0.4"` under `[dev-dependencies]` and
place the test in your project's `tests/` directory. It uses the default
`SELECT 1` response and an unencrypted loopback connection:

```rust,no_run
use mssql_mock_tds::MockTdsServer;
use mssql_tds::connection::client_context::ClientContext;
use mssql_tds::connection::tds_client::ResultSet;
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::EncryptionSetting;
use tokio::sync::oneshot;

#[tokio::test]
async fn query_mock_server() -> Result<(), Box<dyn std::error::Error>> {
    let server = MockTdsServer::new("127.0.0.1:0").await?;
    let addr = server.local_addr();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

    let result: mssql_tds::core::TdsResult<()> = async {
        let mut context = ClientContext::default();
        context.user_name = "test-user".into();
        context.password = "test-only".into();
        context.encryption_options.mode = EncryptionSetting::PreferOff;

        let provider = TdsConnectionProvider {};
        let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
        let mut client = provider.create_client(context, &datasource, None).await?;
        client.execute("SELECT 1".into(), ()).await?;
        assert!(client.on_rows());
        assert!(client.next_row().await?.is_some());
        assert!(client.next_row().await?.is_none());
        client.close_query().await?;
        client.close_connection().await?;
        Ok(())
    }
    .await;

    shutdown_tx
        .send(())
        .map_err(|_| "mock server stopped early")?;
    task.await??;
    result?;
    Ok(())
}
```

The listener is bound before spawning, so no startup sleep is needed.
`run_with_shutdown` stops accepting connections; it does not join existing
connection tasks. Close test clients before signalling shutdown.

Connection snapshots are available through `connection_store()` during login
and request processing, not just at teardown. For close-after-query tests, wait
for `ConnectionStore::is_transport_closed(conn_id)` before issuing the operation
that should trigger recovery. This flag is published after the handler has
released its transport; a received-request count alone does not establish closure.

### TLS in library tests

Load a PKCS#12 identity on any supported platform, then choose the TLS constructor:

```rust,no_run
use mssql_mock_tds::{MockTdsServer, load_identity_from_file};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let password = std::env::var("TEST_PFX_PASSWORD")?;
    let identity = load_identity_from_file("identity.pfx", &password)?;
    let server = MockTdsServer::new_with_strict_tls("127.0.0.1:1433", identity).await?;
    server.run().await?;
    Ok(())
}
```

For TDS 7.4, use `new_with_tls(addr, Some(identity))`; passing `None` disables
TLS. Non-Windows tests can also use `create_test_identity(cert_pem, key_pem)`.
Configure the client to trust the test certificate and validate its hostname;
do not carry test-only trust bypasses into production.

### Delays and injected errors

Register a delayed error to exercise client timeout or error handling:

```rust,no_run
use mssql_mock_tds::{MockTdsServer, QueryResponse, TerminalError};
use std::time::Duration;

async fn configure(server: &MockTdsServer) {
    server.query_registry().lock().await.register(
        "SELECT blocked",
        QueryResponse::error_only(TerminalError::new(1222, 16, "Lock request timed out."))
            .with_delay(Duration::from_millis(250)),
    );
}
```

Use `with_info_tokens` for messages before rows, `with_leading_error` for an
error followed by a result set, and `register_with_trailing_info` for messages
after rows. `LOGIN_DELAY_KEY`, `RPC_DELAY_KEY`, and `TM_BEGIN_DELAY_KEY` delay
login, RPCs no registration answers (including `sp_unprepare`), and
transaction-begin replies respectively.

`register_with_data_classification` and `register_result_sets` (with
`ResultSetResponse`) send raw DATACLASSIFICATION token bytes after a result
set's metadata. `set_data_classification_ack` (`DataClassificationAck`) controls
how Login7's Data Classification request is acknowledged; with
`set_session_recovery` and `close_connection_after`, tests can drive session
recovery. Under MARS, `fin_session_after` closes the session that answered a
SQL batch with a server `FIN` once its response, and an ATTENTION's
acknowledgment the session still owes, are sent; a batch an ATTENTION cancels
gets no `FIN`, and one also given `close_connection_after` closes the
connection instead, with no `FIN` first. A request sent before the response to
the previous one ended waits for that response, as MS-TDS 3.3.5.9 asks of a
server; under MARS it is also recorded in
`SmpConnectionDetails::protocol_violations`. A caller that expects success
checks that this list is empty: the mock keeps answering after a deviation it
tolerates. Under MARS from TDS 7.3 on, a request packet that does not end its
message but is shorter than the packet size (MS-TDS 2.2.3.1.3) is recorded
there too; the mock still answers the request. A request carrying
`RESETCONNECTION` on SQL batch, RPC, or transaction-manager requests is
acknowledged with its `ENVCHANGE` (type 18) before its response tokens
(including delayed transaction-begin replies) by default, with or without MARS;
call `set_reset_connection_ack(false)` or set
`SmpMockConfig::omit_reset_connection_ack` to model a server that omits the
acknowledgement. `set_database_change` and `set_language_change` prefix a
SQL batch's answer with a Database or Language `ENVCHANGE` whether or not the
batch is registered; `set_update_count` answers a SQL batch with a final
`DONE_COUNT` reporting updated rows while still honoring any delay on an empty
registered response, env changes, and `close_connection_after` (rejecting
registered responses that carry columns, rows, info tokens, errors, or metadata).
Registering a query, with `register` or any `register_*` method, clears its
`close_connection_after`, `fin_session_after`, `set_database_change`,
`set_language_change` and `set_update_count` settings, so call these setters
after `register`. `ConnectionStore::login_details` reports whether a Login7 was
a session-recovery reconnect and, if so, which database its recovery data asked
to return to.

## Current limitations

| Area | Behavior |
|---|---|
| SQL execution | No SQL engine or persistent data. Batch matching is case-insensitive and exact after parsing; no regex or wildcard matching. |
| Unregistered requests | Unmatched SQL batches and RPCs return an empty DONE response, not an unknown-query error. Register expected responses explicitly. |
| RPC | Implemented MS-TDS 2.2.6.6 system procedures (`sp_executesql`, `sp_prepare`, `sp_prepexec`, `sp_execute`, and `sp_unprepare`) work identically by `ProcID` or by `ProcName` (optionally `sys.`/`dbo.`-qualified and bracket-delimited). `sp_executesql`, `sp_prepare`, and `sp_prepexec` parse their `@stmt` parameter (`NVARCHAR`, `NVARCHAR(MAX)` PLP, `NCHAR`, or `NTEXT`) and match it case-insensitively and exactly, like SQL batches. Prepared handles are shared across both encodings on the same connection. An unknown or freed handle returns an empty DONE after `RPC_DELAY_KEY`'s delay. `sp_unprepare` frees a handle only when passed exactly one argument; extra-argument calls keep the handle and return a lookup-miss `DONE` (where SQL Server returns error `8144`). A trailing `NoExecFlag` (`0xFE`) on any validated RPC answers error `590` (state `1`) and `DONEPROC` (`DONE_ERROR`) without executing the procedure or mutating handles. Server-cursor system procedures (`sp_cursor*`, `ProcID 1..=9`) and `sp_prepexecrpc` (`ProcID 14`) are not implemented. After wire validation, valid calls close with `ProtocolError::UnsupportedByMock` without recording a client protocol violation. Other named procedures match their exact procedure name first and otherwise fall back to the longest matching registered uppercase UTF-16LE key in the raw request. Spec-valid multi-RPC batches (a second RPC following `BatchFlag` `0xFF` or `NoExecFlag` `0xFE`) are not executed; every trailing RPC is validated against `MS-TDS 2.2.6.6` and valid batches close the connection with `ProtocolError::UnsupportedByMock` without recording a client protocol violation, while malformed tails record `ProtocolError::Protocol`. No general parameter decoder, stored-procedure execution, or cursor engine. |
| `sp_prepare` | Pass `@handle` as OUTPUT (otherwise error 591). Omit [`@options`](https://learn.microsoft.com/en-us/sql/relational-databases/system-stored-procedures/sp-prepare-transact-sql) or send `int` 1. Both describe a single registered rowset without returning rows and allocate a handle on success. A live OUTPUT `@handle` is freed whenever at least three arguments are sent without `NoExecFlag`, even if preparation then fails with 214 or a registered `terminal_error`; fewer arguments, a by-value handle (591), or `NoExecFlag` (error 590, state 1) keep it. The mock uses registered columns and result-set count, not SQL parsing; it omits metadata for zero columns or multiple sets, and returns status 8182 for multiple sets as SQL Server did for two `SELECT`s. Other supported option values or types, including `0` and `NULL`, return error 214 and a NULL handle without closing the connection. Even with `fDefaultValue`, the encoded value matters: NULL fails, `int` 1 succeeds. A registered `terminal_error` also fails preparation without allocating a handle. |
| `sp_prepexec` | Pass `@handle` as OUTPUT. A by-value handle returns error 591 without running the statement or releasing a live handle; an OUTPUT handle that is live is released whenever at least three arguments are sent without `NoExecFlag` (even when replacement preparation fails), and replaced on success. Both procedures return the handle under the request's parameter name, even an empty one, as SQL Server does. Unlike SQL Server, the mock's result sets close without the `DONE_COUNT` bit, and a by-value call by name gets an error with an empty procedure name, where SQL Server sends `sp_prepexec`. |
| Transactions | Begin/commit/rollback messages are acknowledged; a commit or rollback with `fBeginXact` also begins the next transaction. A rollback to a savepoint set by a `TM_SAVE_XACT` request keeps the transaction, and a name matching no savepoint or the transaction's fails with `6401`, as measured on SQL Server 2025; names set by `SAVE TRAN` or `BEGIN TRAN` text are unknown to the mock. Requests are recorded in `ConnectionInfo::transaction_manager_requests`. Isolation and data changes are not enforced, and requests outside a transaction are answered as if one were open, where SQL Server fails them with `3902`, `3903` or `628`. Over SMP, while another session has unsent output, the mock refuses `COMMIT`, `SAVE` and rollback to a savepoint (error `3981`, then the `ENVCHANGE` ending the transaction), outer `BEGIN` (error `3988`) and a full `ROLLBACK` that begins the next transaction (the `ENVCHANGE` ending the transaction, then `3988`), and runs a full `ROLLBACK`, as observed on SQL Server 2025. It also refuses beside a request that has sent nothing yet, which SQL Server waits for, and doesn't send the other session's `3998` ending. `SmpMockConfig::empty_eom_after_response` with `empty_eom_delay` holds back the packet ending each response to keep a finished request pending meanwhile, and `SmpConnectionDetails::tm_requests_beside_pending` records transaction requests received beside a pending request. |
| Session reset | `RESETCONNECTION` / `RESETCONNECTIONSKIPTRAN` clears connection-wide prepared plans before request dispatch (keeping handle IDs monotonic); other session, database, and transaction state remains unmodeled and only the `ENVCHANGE` acknowledgment is emitted. |
| Types and metadata | Only the types above are exposed, and every column is reported as nullable; metadata is simplified, not a full SQL Server schema model. |
| Decimal input validation | The mock accepts compact and zero-padded `DECIMAL`/`NUMERIC` values (5, 9, 13 or 17 bytes including sign) within the declared length, and any declared length of 5, 9, 13 or 17 for precisions 1 to 38, even below the precision's usual width. It rejects an unscaled magnitude that exceeds the declared precision, even if it fits the wire width, and a value longer than the declared length, including in BulkLoad, where SQL Server accepted one. This does not add decimal result columns or execution support for TVPs or `sql_variant`. |
| Bulk load & extended types | Over SMP, `BulkLoad` (`0x07`) stream validation does not yet implement `IMAGE` (`0x22`), `TEXT` (`0x23`), `SQL_VARIANT` (`0x62`), `NTEXT` (`0x63`), or `VECTOR` (`0xF5`) columns, and RPC parameter validation does not yet implement `SQL_VARIANT` (`0x62`), `UDT` (`0xF0`), `TVP` (`0xF3`), or `VECTOR` (`0xF5`); those spec-valid types close the connection with `ProtocolError::UnsupportedByMock` rather than recording a client protocol violation (while `UDT` and `TVP` remain client violations in `BulkLoad` per `MS-TDS 2.2.6.1`). Non-SMP connections close on any `BulkLoad` request. |
| Packet sizes | Responses are fragmented across the advertised 4096-byte TDS packets, including when prepending `RESETCONNECTION` or `ENVCHANGE` tokens. A client packet whose header Length is longer than 4096 bytes, or shorter than the 8-byte header, closes the connection. Multi-packet `LOGIN7` and `FEDAUTH_TOKEN` messages are reassembled before authentication, and SQL batches, RPCs, and transaction-manager requests before dispatch. A `LOGIN7` longer than 131,071 bytes (MS-TDS 2.2.6.4) closes the connection as soon as it is exceeded; SQL Server 2025 LocalDB already closed one of 48,354 bytes. `FEDAUTH_TOKEN` and requests have no mock size limit: SQL Server allows a batch of 65,536 × the packet size, and LocalDB ran a 2 MB batch and an RPC carrying an 8 MB value. |
| Authentication | Login flows and token inspection are test aids, not credential verification. |
| TLS redirection | CLI redirection is ignored in TLS modes; public constructors do not combine TLS with redirection. |

## Development

From the repository root:

```sh
cargo nextest run --frozen -p mssql-mock-tds
cargo nextest run --frozen -p mssql-tds --test test_mock_server --test test_mock_server_tls --test test_mock_server_fedauth
```

The mock crate includes fixed-byte TDS cases and a raw SMP peer independent of
the mock's SMP encoder/decoder; no platform-specific database driver is needed.
The raw peer's TDS 7.4 TLS + MARS login test and `test_mock_server_tls` require
[test certificates](https://github.com/microsoft/mssql-rs/blob/main/mssql-tds/tests/test_certificates/README.md).
No live SQL Server is needed for the mock-server tests.

| Module | Responsibility |
|---|---|
| `server` | Connections, login flows, routing, and lifecycle |
| `smp` | The server-side MC-SMP (MARS) engine, `SmpMockConfig` fault injection, and per-connection SMP telemetry |
| `protocol` | TDS packets and token encoding/decoding |
| `query_response` | Typed fixtures, query registry, and injection controls |
| `prepared` | Prepared statements and system RPC dispatch: `sp_executesql`, `sp_prepare`, `sp_prepexec`, `sp_execute`, and `sp_unprepare` |
| `tls_helper`, `tds_tls_wrapper` | Certificate loading and TDS-wrapped TLS |

## Future enhancements

Potential extensions, not a committed release roadmap:

- Additional SQL types and NULL encodings, including decimal and date/time.
- SQL-aware query matching and general RPC parameter decoding.
- Transaction and cursor simulation beyond protocol acknowledgements.
- TLS-enabled redirection.

See the [API reference](https://docs.rs/mssql-mock-tds) for response types,
TLS constructors, and test controls.

## License

MIT
