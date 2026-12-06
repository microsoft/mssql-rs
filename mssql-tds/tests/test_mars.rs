// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! End-to-end MARS (`[MC-SMP]`) integration tests against `mssql-mock-tds`.

use std::time::Duration;

use mssql_mock_tds::{
    ATTENTION_DELAY_KEY, ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row,
    SmpMockConfig, SqlDataType,
};
use mssql_tds::connection::client_context::ClientContext;
use mssql_tds::connection::tds_client::{
    BatchErrorMode, ExecuteOptions, ResultSet, StatementResult, TdsClient, TdsRequest,
};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::{CancelHandle, EncryptionOptions, EncryptionSetting};
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::error::Error;
use mssql_tds::message::transaction_management::TransactionIsolationLevel;
use mssql_tds::token::tokens::SqlCollation;
use tokio::sync::oneshot;

fn mars_context(_addr: std::net::SocketAddr) -> ClientContext {
    let mut ctx = ClientContext::default();
    ctx.user_name = "sa".to_string();
    ctx.password = "MockPassword123!".to_string();
    ctx.database = "master".to_string();
    ctx.encryption_options = EncryptionOptions {
        mode: EncryptionSetting::PreferOff,
        trust_server_certificate: true,
        host_name_in_cert: None,
        server_certificate: None,
    };
    ctx.mars_enabled = true;
    ctx
}

fn int_rows_response(col_name: &str, values: &[i32]) -> QueryResponse {
    let columns = vec![ColumnDefinition::new(col_name, SqlDataType::Int)];
    let rows = values
        .iter()
        .map(|&v| Row::new(vec![ColumnValue::Int(v)]))
        .collect();
    QueryResponse::new(columns, rows)
}

async fn first_smp_details(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) -> mssql_mock_tds::SmpConnectionDetails {
    let guard = store.lock().await;
    let &conn_id = guard.all().keys().next().expect("stored connection");
    guard.smp_details(conn_id).expect("smp details").clone()
}

/// Reset bits (`MS-TDS 2.2.3.1.2`: 0x08 RESETCONNECTION, 0x10
/// RESETCONNECTIONSKIPTRAN) of the request packets that carried one, in order.
fn reset_bits(smp: &mssql_mock_tds::SmpConnectionDetails) -> Vec<u8> {
    smp.tds_packets
        .iter()
        .map(|packet| packet.status & 0x18)
        .filter(|&bits| bits != 0)
        .collect()
}

async fn start_mars_server(
    config: SmpMockConfig,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::QueryRegistry>>,
    std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(config);
    let addr = server.local_addr();
    let registry = server.query_registry();
    let store = server.connection_store();
    let (tx, rx) = oneshot::channel();
    // The listener is bound in `new`; connections queue until `run` accepts.
    let handle = tokio::spawn(async move { server.run_with_shutdown(rx).await });
    (addr, registry, store, tx, handle)
}

/// Polls the mock's telemetry until `ready` holds; fails after 5 s.
async fn wait_for_smp_details(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    ready: impl Fn(&mssql_mock_tds::SmpConnectionDetails) -> bool,
) -> mssql_mock_tds::SmpConnectionDetails {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let smp = first_smp_details(store).await;
        if ready(&smp) {
            return smp;
        }
        assert!(std::time::Instant::now() < deadline, "timed out: {smp:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn connect_client(
    ctx: ClientContext,
    addr: std::net::SocketAddr,
) -> mssql_tds::core::TdsResult<TdsClient> {
    let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
    let provider = TdsConnectionProvider {};
    provider.create_client(ctx, &datasource, None).await
}

fn expect_int(row: &[ColumnValues]) -> i32 {
    match row.first() {
        Some(ColumnValues::Int(v)) => *v,
        other => panic!("expected Int column, got {other:?}"),
    }
}

#[tokio::test]
async fn mock_mars_concurrent_interleaved_requests() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows_response("v", &[10, 11, 12]));
        reg.register("SELECT 2", int_rows_response("v", &[20, 21, 22]));
        reg.register("SELECT 3", int_rows_response("v", &[30, 31, 32]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    assert!(client.is_mars_enabled());

    let mut r1 = client.create_request().unwrap();
    let mut r2 = client.create_request().unwrap();
    let mut r3 = client.create_request().unwrap();

    assert_eq!(
        r1.execute("SELECT 1".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(
        r2.execute("SELECT 2".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(
        r3.execute("SELECT 3".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(client.active_mars_request_count(), 3);

    // Interleave row fetches across all three open result sets simultaneously.
    for i in 0..3 {
        assert_eq!(expect_int(&r1.next_row().await.unwrap().unwrap()), 10 + i);
        assert_eq!(expect_int(&r2.next_row().await.unwrap().unwrap()), 20 + i);
        assert_eq!(expect_int(&r3.next_row().await.unwrap().unwrap()), 30 + i);
    }
    assert!(r1.next_row().await.unwrap().is_none());
    assert!(r2.next_row().await.unwrap().is_none());
    assert!(r3.next_row().await.unwrap().is_none());

    r1.close_query().await.unwrap();
    r2.close_query().await.unwrap();
    r3.close_query().await.unwrap();
    assert_eq!(client.active_mars_request_count(), 0);
    assert_eq!(client.mars_cached_session_count(), 3);

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;

    let smp = first_smp_details(&store).await;
    assert!(smp.mars_negotiated);
    assert_eq!(smp.smp_syn_count, 3);
}

/// A login the shared-memory shortcut completes starts SMP like any other, so
/// the client does not speak plain TDS on a connection the server multiplexes.
/// The pipe `\\.\pipe\SQLLocal\<instance>` that a local named instance's
/// shortcut opens before SSRP is relayed to the mock server.
#[cfg(windows)]
#[tokio::test]
async fn mock_mars_starts_after_a_shared_memory_login() {
    use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};

    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry
        .lock()
        .await
        .register("SELECT 1", int_rows_response("v", &[7]));
    let instance = format!("MARS{}", std::process::id());
    let mut pipe = ServerOptions::new()
        .first_pipe_instance(true)
        .pipe_mode(PipeMode::Message)
        .create(format!(r"\\.\pipe\SQLLocal\{instance}"))
        .expect("create the shared-memory pipe");
    let relay = tokio::spawn(async move {
        pipe.connect()
            .await
            .expect("accept the shared-memory client");
        let mut server = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect to the mock server");
        let _ = tokio::io::copy_bidirectional(&mut pipe, &mut server).await;
    });

    let provider = TdsConnectionProvider {};
    let mut client = tokio::time::timeout(
        Duration::from_secs(10),
        provider.create_client(mars_context(addr), &format!(r".\{instance}"), None),
    )
    .await
    .expect("shared-memory login settled")
    .expect("MARS over shared memory");
    assert!(client.is_mars_enabled());

    let mut request = client.create_request().unwrap();
    assert_eq!(
        request.execute("SELECT 1".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 7);
    request.close_query().await.unwrap();
    drop(request);

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let _ = relay.await;
    assert!(first_smp_details(&store).await.mars_negotiated);
}

#[tokio::test]
async fn mock_mars_split_smp_frames_and_zero_byte_data() {
    let cfg = SmpMockConfig {
        split_smp_data_chunk_size: Some(13),
        emit_zero_byte_data_before_response: true,
        ..Default::default()
    };
    let (addr, registry, _store, shutdown_tx, server_handle) = start_mars_server(cfg).await;
    {
        let mut reg = registry.lock().await;
        let vals: Vec<i32> = (1..=20).collect();
        reg.register("SELECT MANY", int_rows_response("n", &vals));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let (mut req, res) = client
        .execute_request("SELECT MANY".to_string(), ())
        .await
        .unwrap();
    assert_eq!(res, StatementResult::Rows);
    let mut got = Vec::new();
    while let Some(row) = req.next_row().await.unwrap() {
        got.push(expect_int(&row));
    }
    assert_eq!(got, (1..=20).collect::<Vec<_>>());
    req.close_query().await.unwrap();

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_primary_client_backward_compat_and_cache() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 42", int_rows_response("v", &[42]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    for _ in 0..5 {
        let res = client.execute("SELECT 42".to_string(), ()).await.unwrap();
        assert_eq!(res, StatementResult::Rows);
        let row = client.next_row().await.unwrap().unwrap();
        assert_eq!(expect_int(&row), 42);
        assert!(client.next_row().await.unwrap().is_none());
        client.close_query().await.unwrap();
    }

    assert_eq!(client.active_mars_request_count(), 0);
    assert_eq!(client.mars_cached_session_count(), 1);

    // Inspect live telemetry BEFORE close_connection() flushes graceful FINs for cached sessions.
    let smp = first_smp_details(&store).await;
    assert_eq!(smp.smp_syn_count, 1);
    assert_eq!(smp.smp_fin_count, 0);

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// The primary client gives its session back wherever its response ends — its
/// last row read, a final update count, a later result read to its end — with
/// no `close_query`, so nothing stays active to block a reset. A response that
/// a cancelled read ended is given back once the connection's idleness is
/// checked: by the idle wait, a recycle, or a reset.
#[tokio::test]
async fn mock_mars_primary_releases_its_session_where_the_response_ends() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let values: Vec<i32> = (0..100_000).collect();
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 42", int_rows_response("v", &[42]));
        reg.set_update_count("UPDATE T SET A = 1", 2);
        reg.register_result_sets(
            "SELECT 1; SELECT 2",
            vec![
                mssql_mock_tds::ResultSetResponse::new(int_rows_response("a", &[1]), Vec::new()),
                mssql_mock_tds::ResultSetResponse::new(int_rows_response("b", &[2]), Vec::new()),
            ],
        );
        reg.register("SELECT BIG", int_rows_response("v", &values));
        reg.register(
            "SELECT FAIL",
            QueryResponse::error_only(mssql_mock_tds::TerminalError::new(
                208,
                16,
                "Invalid object name 'T'.",
            )),
        );
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let assert_released = |client: &TdsClient, how: &str| {
        assert_eq!(client.active_mars_request_count(), 0, "{how}");
        assert_eq!(client.mars_cached_session_count(), 1, "{how}");
    };

    assert_eq!(
        client.execute("SELECT 42".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&client.next_row().await.unwrap().unwrap()), 42);
    assert!(client.next_row().await.unwrap().is_none());
    assert_released(&client, "last row read");

    assert_eq!(
        client
            .execute("UPDATE T SET A = 1".to_string(), ())
            .await
            .unwrap(),
        StatementResult::NoRows {
            rows_affected: Some(2)
        }
    );
    assert_released(&client, "final update count");

    assert_eq!(
        client
            .execute("SELECT 1; SELECT 2".to_string(), ())
            .await
            .unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&client.next_row().await.unwrap().unwrap()), 1);
    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
    assert_eq!(expect_int(&client.next_row().await.unwrap().unwrap()), 2);
    assert!(client.next_row().await.unwrap().is_none());
    assert_released(&client, "last result read");

    let failed = client
        .execute(
            "SELECT FAIL".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await;
    assert!(
        matches!(failed, Err(Error::SqlServerError { .. })),
        "{failed:?}"
    );
    assert!(!client.complete_failed_statement().await.unwrap());
    assert_released(&client, "failed last statement completed");

    for check in ["idle wait", "recycle", "reset"] {
        let cancel = CancelHandle::new();
        let options = ExecuteOptions {
            cancel: Some(&cancel),
            ..Default::default()
        };
        client
            .execute("SELECT BIG".to_string(), options)
            .await
            .unwrap();
        client.next_row().await.unwrap().unwrap();
        cancel.cancel();
        let cancelled = loop {
            match client.next_row().await {
                Ok(Some(_)) => {}
                other => break other,
            }
        };
        assert!(
            matches!(cancelled, Err(Error::OperationCancelledError(_))),
            "{check}: {cancelled:?}"
        );
        assert!(!client.has_open_batch(), "{check}");
        match check {
            "idle wait" => client.wait_for_mars_idle(Some(5), None).await.unwrap(),
            "recycle" => client.try_revoke_if_idle().unwrap(),
            _ => client.try_prepare_reset_connection(false).unwrap(),
        }
        assert_released(&client, check);
    }

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A request's results belong to the request, not to the session it borrowed:
/// once its response ends and the session goes back to the cache, it still
/// reports that response's messages and counts, until its next command.
#[tokio::test]
async fn mock_mars_request_keeps_its_outputs_after_releasing_its_session() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register_with_trailing_info(
            "SELECT 7",
            int_rows_response("v", &[7]),
            vec![mssql_mock_tds::InfoMessage::new(
                50000,
                10,
                "after the rows",
            )],
        );
        reg.set_update_count("UPDATE T SET A = 1", 3);
    }
    let client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut request = client.create_request().unwrap();

    assert_eq!(
        request.execute("SELECT 7".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 7);
    assert!(request.next_row().await.unwrap().is_none());
    assert_eq!(request.advance().await.unwrap(), StatementResult::End);
    assert_eq!(client.active_mars_request_count(), 0);
    let messages: Vec<_> = request
        .info_messages()
        .iter()
        .map(|info| info.message.clone())
        .collect();
    assert_eq!(messages, ["after the rows"]);
    assert_eq!(request.take_info_messages().len(), 1);
    assert!(request.info_messages().is_empty());

    assert_eq!(
        request
            .execute("UPDATE T SET A = 1".to_string(), ())
            .await
            .unwrap(),
        StatementResult::NoRows {
            rows_affected: Some(3)
        }
    );
    assert_eq!(client.active_mars_request_count(), 0);
    assert_eq!(request.last_rows_affected(), 3);
    assert_eq!(request.take_dml_result_counts(), [3]);

    // A command that fails before it gets a session reports none of the last one's results.
    let cancel = CancelHandle::new();
    cancel.cancel();
    let cancelled = request
        .execute(
            "SELECT 1".to_string(),
            ExecuteOptions {
                cancel: Some(&cancel),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(cancelled, Err(Error::OperationCancelledError(_))),
        "{cancelled:?}"
    );
    assert_eq!(request.last_rows_affected(), -1);

    assert_eq!(
        request.execute("SELECT 1".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    request.close_query().await.unwrap();
    assert_eq!(request.last_rows_affected(), -1);
    assert!(request.info_messages().is_empty());

    drop(request);
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_server_declines_mars_returns_error() {
    let cfg = SmpMockConfig {
        mars_supported: false,
        ..Default::default()
    };
    let (addr, _reg, _store, shutdown_tx, server_handle) = start_mars_server(cfg).await;

    let err = connect_client(mars_context(addr), addr)
        .await
        .expect_err("server declining MARS must fail cleanly");
    assert!(
        matches!(&err, Error::ProtocolError(msg) if msg.contains("does not support MARS")),
        "expected the PRELOGIN refusal, got {err:?}"
    );

    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_pre_2005_server_version_rejected() {
    let cfg = SmpMockConfig {
        prelogin_major_version: 8,
        ..Default::default()
    };
    let (addr, _reg, _store, shutdown_tx, server_handle) = start_mars_server(cfg).await;

    let err = connect_client(mars_context(addr), addr)
        .await
        .expect_err("SQL Server 2000 (major 8) must reject MARS");
    assert!(
        matches!(&err, Error::ProtocolError(msg) if msg.contains("major version 8")),
        "expected the PRELOGIN version refusal, got {err:?}"
    );

    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_pre_tds72_version_rejected() {
    let cfg = SmpMockConfig {
        login_ack_tds_version: 0x7100_0001,
        ..Default::default()
    };
    let (addr, _reg, _store, shutdown_tx, server_handle) = start_mars_server(cfg).await;

    let err = connect_client(mars_context(addr), addr)
        .await
        .expect_err("TDS 7.1 must reject MARS");
    assert!(
        matches!(&err, Error::ProtocolError(msg) if msg.contains("0x71000001")),
        "expected the LOGINACK TDS version refusal, got {err:?}"
    );

    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Each MARS session's SYN advertises the receive window its server's LOGINACK
/// version earns (spec-ambiguities.md, MC-SMP 3.1.3.1 / 3.1.5.2.3): the spec's
/// four packets below SQL Server 2017 (major 14), and from it on 512 KiB of
/// credit, which at the mock's 4096-byte packets is clamped to 64 packets. The
/// connection session recovery opens advertises the same.
#[tokio::test]
async fn mock_mars_sessions_advertise_the_window_their_server_version_earns() {
    for major in 10..=19u8 {
        let expected = if major >= 14 { 64 } else { 4 };
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig {
                prelogin_major_version: major,
                ..Default::default()
            })
            .await;
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT 1", int_rows_response("v", &[1]));
            reg.set_session_recovery(true);
        }
        let mut ctx = mars_context(addr);
        ctx.connect_retry_count = 1;
        ctx.connect_retry_interval = 0;
        let mut client = connect_client(ctx, addr).await.expect("MARS connect");
        for round in 0..2 {
            if round == 1 {
                client.abort_mars_transport();
                assert!(client.mars_awaits_recovery(), "major {major}");
            }
            let (mut request, _) = client
                .execute_request("SELECT 1".to_string(), ())
                .await
                .unwrap_or_else(|error| panic!("major {major} round {round}: {error:?}"));
            assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 1);
            request.close_query().await.unwrap();
        }
        assert_eq!(client.connection_recovery_count(), 1, "major {major}");
        let _ = client.close_connection().await;

        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let store = store.lock().await;
        let mut windows: Vec<(bool, Vec<u32>)> = store
            .all()
            .keys()
            .map(|&id| {
                let recovered = store
                    .login_details(id)
                    .is_some_and(|login| login.recovery_login);
                let syns = store.smp_details(id).unwrap().syn_windows.iter();
                (recovered, syns.map(|&(_, window)| window).collect())
            })
            .collect();
        windows.sort();
        assert_eq!(
            windows,
            [(false, vec![expected]), (true, vec![expected])],
            "major {major}"
        );
    }
}

#[tokio::test]
async fn mock_mars_session_cache_25_sequential_reuses_single_syn() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 7", int_rows_response("v", &[7]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    for _ in 0..25 {
        let mut req = client.create_request().unwrap();
        assert_eq!(
            req.execute("SELECT 7".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(expect_int(&req.next_row().await.unwrap().unwrap()), 7);
        assert!(req.next_row().await.unwrap().is_none());
        req.close_query().await.unwrap();
    }
    assert_eq!(client.mars_cached_session_count(), 1);

    // Inspect live telemetry BEFORE close_connection() flushes graceful FIN for the cached session.
    let smp = first_smp_details(&store).await;
    assert_eq!(smp.smp_syn_count, 1);
    assert_eq!(smp.smp_fin_count, 0);

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_session_cache_15_concurrent_bounds_at_10_and_fins_5() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT C", int_rows_response("v", &[1, 2]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let mut reqs = Vec::with_capacity(15);
    for _ in 0..15 {
        let mut req = client.create_request().unwrap();
        assert_eq!(
            req.execute("SELECT C".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(expect_int(&req.next_row().await.unwrap().unwrap()), 1);
        reqs.push(req);
    }
    assert_eq!(client.active_mars_request_count(), 15);

    for mut req in reqs {
        assert_eq!(expect_int(&req.next_row().await.unwrap().unwrap()), 2);
        assert!(req.next_row().await.unwrap().is_none());
        req.close_query().await.unwrap();
    }
    assert_eq!(client.active_mars_request_count(), 0);
    assert_eq!(client.mars_cached_session_count(), 10);

    // The five overflow sessions are closed with FIN before close_connection().
    let smp = wait_for_smp_details(&store, |smp| smp.smp_fin_count >= 5).await;
    assert_eq!(smp.smp_syn_count, 15);
    assert_eq!(smp.smp_fin_count, 5);

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_try_revoke_if_idle_rejects_active_and_revokes_idle() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows_response("v", &[1]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut active = client.create_request().unwrap();
    let mut idle_stale = client.create_request().unwrap();

    assert_eq!(
        active.execute("SELECT 1".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    // Active request open -> try_revoke_if_idle MUST reject.
    assert!(matches!(
        client.try_revoke_if_idle(),
        Err(Error::UsageError(_))
    ));

    active.close_query().await.unwrap();
    client.try_revoke_if_idle().expect("idle revoke succeeds");

    // Pre-revoke idle handle must now fail as revoked.
    let err = idle_stale
        .execute("SELECT 1".to_string(), ())
        .await
        .expect_err("revoked handle must be rejected");
    assert!(matches!(err, Error::UsageError(_)));

    // Newly created handle after revocation works normally.
    let mut fresh = client.create_request().unwrap();
    assert_eq!(
        fresh.execute("SELECT 1".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    fresh.close_query().await.unwrap();

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_reset_connection_quiescence_and_ack() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 9", int_rows_response("v", &[9]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let mut r1 = client.create_request().unwrap();
    let mut stale = client.create_request().unwrap();
    assert_eq!(
        r1.execute("SELECT 9".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );

    // Reject while active request exists.
    assert!(matches!(
        client.try_prepare_reset_connection(false),
        Err(Error::UsageError(_))
    ));

    r1.close_query().await.unwrap();
    client
        .try_prepare_reset_connection(false)
        .expect("reset arm succeeds when idle");
    assert!(client.reset_pending());

    // Pre-reset handle is revoked.
    assert!(matches!(
        stale.execute("SELECT 9".to_string(), ()).await,
        Err(Error::UsageError(_))
    ));

    // Fresh handle carries RESETCONNECTION and receives ack.
    let mut carrier = client.create_request().unwrap();
    assert_eq!(
        carrier.execute("SELECT 9".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&carrier.next_row().await.unwrap().unwrap()), 9);
    carrier.close_query().await.unwrap();
    assert!(!client.reset_pending());

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;

    let smp = first_smp_details(&store).await;
    assert_eq!(smp.reset_connection_count, 1);
    assert_eq!(
        reset_bits(&smp),
        vec![0x08],
        "RESETCONNECTION, not SKIPTRAN"
    );
}

#[tokio::test]
async fn mock_mars_reset_connection_missing_ack_fails_closed() {
    let cfg = SmpMockConfig {
        omit_reset_connection_ack: true,
        ..Default::default()
    };
    let (addr, registry, _store, shutdown_tx, server_handle) = start_mars_server(cfg).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 9", int_rows_response("v", &[9]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();

    let mut carrier = client.create_request().unwrap();
    let err = carrier
        .execute("SELECT 9".to_string(), ())
        .await
        .expect_err("missing RESETCONNECTION ack must fail closed");
    assert!(
        matches!(err, Error::ConnectionResetNotAcknowledged),
        "expected ConnectionResetNotAcknowledged, got {err:?}"
    );
    assert!(client.is_connection_dead());

    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_dirty_drop_of_buffered_response_drains_locally() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT BIG", int_rows_response("v", &[1, 2, 3, 4, 5]));
        reg.register("SELECT OK", int_rows_response("v", &[99]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    {
        let mut leaky = client.create_request().unwrap();
        assert_eq!(
            leaky.execute("SELECT BIG".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        // Read only 1 of 5 rows, then drop without calling close_query().
        assert_eq!(expect_int(&leaky.next_row().await.unwrap().unwrap()), 1);
    }

    // The background cleanup task holds an active-request token.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while client.active_mars_request_count() != 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "cleanup did not settle"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!client.is_connection_dead());

    let (mut fresh, res) = client
        .execute_request("SELECT OK".to_string(), ())
        .await
        .unwrap();
    assert_eq!(res, StatementResult::Rows);
    assert_eq!(expect_int(&fresh.next_row().await.unwrap().unwrap()), 99);
    fresh.close_query().await.unwrap();

    // The whole response had arrived, so it was drained without ATTENTION and
    // the session went back to the cache.
    let smp = first_smp_details(&store).await;
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    assert!(
        smp.tds_packets.iter().all(|p| p.packet_type != 0x06),
        "{smp:?}"
    );
    assert_eq!(smp.opened_sids, vec![0]);

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_dirty_drop_settles_while_a_sibling_begins_a_transaction() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    // More than the 64-frame receive window, so the response is still
    // arriving when the request is dropped and settling needs ATTENTION.
    let values: Vec<i32> = (0..100_000).collect();
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT BIG", int_rows_response("v", &values));
        reg.register("SELECT OK", int_rows_response("v", &[99]));
        reg.register(
            ATTENTION_DELAY_KEY,
            QueryResponse::select_one().with_delay(Duration::from_millis(500)),
        );
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    {
        let mut leaky = client.create_request().unwrap();
        assert_eq!(
            leaky.execute("SELECT BIG".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(expect_int(&leaky.next_row().await.unwrap().unwrap()), 0);
    }
    // The dropped request ran in autocommit; a transaction a sibling begins
    // while its DONE_ATTN is delayed is none of its business.
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    wait_for_smp_details(&store, |smp| {
        smp.tds_packets.iter().any(|p| p.packet_type == 0x06)
    })
    .await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while client.active_mars_request_count() != 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "cleanup did not settle"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!client.is_connection_dead());

    let (mut fresh, res) = client
        .execute_request("SELECT OK".to_string(), ())
        .await
        .unwrap();
    assert_eq!(res, StatementResult::Rows);
    assert_eq!(expect_int(&fresh.next_row().await.unwrap().unwrap()), 99);
    fresh.close_query().await.unwrap();
    drop(fresh);
    client.commit_transaction_shared(None, ()).await.unwrap();

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Starts a MARS mock whose `SELECT BIG` outruns the receive window, then drops a
/// request after its first row, so its session settles in the background
/// (ATTENTION, then a DONE_ATTN delayed by `attention_delay`).
async fn mars_client_with_a_settling_request(
    attention_delay: Duration,
) -> (
    TdsClient,
    std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let values: Vec<i32> = (0..100_000).collect();
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT BIG", int_rows_response("v", &values));
        reg.register("SELECT OK", int_rows_response("v", &[99]));
        reg.register(
            ATTENTION_DELAY_KEY,
            QueryResponse::select_one().with_delay(attention_delay),
        );
        // Answers the environment resync a cleanup that gives up calls for.
        reg.register(ENV_PROBE, env_probe_response("tempdb", "us_english"));
    }
    let client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    {
        let mut leaky = client.create_request().unwrap();
        assert_eq!(
            leaky.execute("SELECT BIG".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(expect_int(&leaky.next_row().await.unwrap().unwrap()), 0);
    }
    wait_for_smp_details(&store, |smp| {
        smp.tds_packets.iter().any(|p| p.packet_type == 0x06)
    })
    .await;
    assert_eq!(client.active_mars_request_count(), 1);
    (client, store, shutdown_tx, server_handle)
}

/// A pool recycling a connection waits for a dropped request's session to
/// settle instead of discarding the connection, and the wait ends with its
/// caller's timeout.
#[tokio::test]
async fn mock_mars_reset_waits_for_a_dropped_requests_cleanup() {
    let (mut client, store, shutdown_tx, server_handle) =
        mars_client_with_a_settling_request(Duration::from_millis(1500)).await;
    assert!(matches!(
        client.try_prepare_reset_connection(false),
        Err(Error::UsageError(_))
    ));

    let waited = client.wait_for_mars_idle(Some(1), None).await;
    assert!(matches!(waited, Err(Error::TimeoutError(_))), "{waited:?}");
    let cancel = CancelHandle::new();
    cancel.cancel();
    let waited = client.wait_for_mars_idle(None, Some(&cancel)).await;
    assert!(
        matches!(waited, Err(Error::OperationCancelledError(_))),
        "{waited:?}"
    );
    assert_eq!(client.active_mars_request_count(), 1);

    client.wait_for_mars_idle(None, None).await.unwrap();
    assert_eq!(client.active_mars_request_count(), 0);
    client.try_prepare_reset_connection(false).unwrap();
    let (mut fresh, res) = client
        .execute_request("SELECT OK".to_string(), ())
        .await
        .unwrap();
    assert_eq!(res, StatementResult::Rows);
    assert_eq!(expect_int(&fresh.next_row().await.unwrap().unwrap()), 99);
    fresh.close_query().await.unwrap();
    drop(fresh);
    assert!(!client.is_connection_dead());

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_eq!(reset_bits(&first_smp_details(&store).await), vec![0x08]);
}

/// Closing the connection lets a dropped request's session settle first, so
/// the shutdown still ends the session with a FIN instead of cancelling the
/// settlement and aborting the transport.
#[tokio::test]
async fn mock_mars_close_lets_a_settling_request_finish() {
    let (mut client, store, shutdown_tx, server_handle) =
        mars_client_with_a_settling_request(Duration::from_millis(300)).await;

    client.close_connection().await.unwrap();
    let smp = wait_for_smp_details(&store, |smp| smp.smp_fin_count >= 1).await;
    assert_eq!(smp.opened_sids.len(), 1, "{smp:?}");
    assert_eq!(smp.smp_fin_count, 1);
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");

    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A dropped request whose session does not settle in time is not closed: its
/// request may still be running, and a FIN would leave the server session in
/// the kill state for the next request to find (spec-ambiguities.md, MC-SMP
/// 3.1.4.4). The connection is retired instead.
#[tokio::test]
async fn mock_mars_cleanup_that_does_not_settle_retires_the_connection() {
    let (client, store, shutdown_tx, server_handle) =
        mars_client_with_a_settling_request(Duration::from_secs(10)).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while !client.is_connection_dead() {
        assert!(
            std::time::Instant::now() < deadline,
            "cleanup never gave up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(matches!(
        client.execute_request("SELECT OK".to_string(), ()).await,
        Err(Error::ConnectionClosed(_))
    ));
    let smp = first_smp_details(&store).await;
    assert!(smp.fin_sids.is_empty(), "{smp:?}");

    drop(client);
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// An operation whose future was dropped while its request ran took its parser
/// state with it. Closing its session would leave the server session in the kill
/// state for the connection's next request (spec-ambiguities.md, MC-SMP 3.1.4.4),
/// so the session is cancelled with ATTENTION, read to the acknowledgement
/// without parsing, and reused. The response it skipped may have changed the
/// environment and session state: both are invalidated before the settlement
/// ends, and the next request admitted alone asks the server for the environment.
#[tokio::test]
async fn mock_mars_interrupted_execute_settles_its_session_with_attention() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT SLOW",
            int_rows_response("v", &[1]).with_delay(Duration::from_millis(500)),
        );
        reg.register("SELECT 9", int_rows_response("v", &[9]));
        reg.register(ENV_PROBE, env_probe_response("tempdb", "us_english"));
        reg.register(
            ATTENTION_DELAY_KEY,
            QueryResponse::select_one().with_delay(Duration::from_millis(300)),
        );
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let mut request = client.create_request().unwrap();
    let interrupted = tokio::time::timeout(
        Duration::from_millis(100),
        request.execute("SELECT SLOW".to_string(), ()),
    )
    .await;
    assert!(interrupted.is_err(), "the response is delayed");
    assert!(matches!(
        request.next_row().await,
        Err(Error::UsageError(_))
    ));
    assert_eq!(client.active_mars_request_count(), 1, "still settling");
    assert_eq!(
        client.mars_env_uncertain_and_recovery_disabled(),
        Some((true, true))
    );
    client.wait_for_mars_idle(Some(5), None).await.unwrap();
    assert_eq!(client.mars_cached_session_count(), 1);

    assert_eq!(
        request.execute("SELECT 9".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 9);
    request.close_query().await.unwrap();
    assert!(!client.is_connection_dead());
    assert_eq!(client.current_database(), "tempdb");
    let settled = client.mars_unparsed_settlements().unwrap();
    assert_eq!((settled.attentions, settled.withdrawals), (1, 0));

    let smp = first_smp_details(&store).await;
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    assert!(smp.fin_sids.is_empty(), "{smp:?}");
    assert_eq!(smp.opened_sids, vec![0]);
    let attentions: Vec<u16> = smp
        .tds_packets
        .iter()
        .filter(|p| p.packet_type == 0x06)
        .map(|p| p.sid)
        .collect();
    assert_eq!(attentions, vec![0]);

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A primary-client command dropped before its response arrives leaves the
/// response owed on its session, which its statement state cannot show. The
/// session is settled with ATTENTION like an interrupted request's and cached
/// again, and the environment it may have changed is asked for; inside a
/// transaction the connection is retired. A lease's command dropped the same
/// way settles the same way. No session whose request may still run is closed.
#[tokio::test]
async fn mock_mars_primary_command_dropped_before_its_response_settles_its_session() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT SLOW",
            int_rows_response("v", &[1]).with_delay(Duration::from_millis(500)),
        );
        reg.register("SELECT 9", int_rows_response("v", &[9]));
        reg.register(ENV_PROBE, env_probe_response("tempdb", "us_english"));
    }
    for in_transaction in [false, true] {
        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        if in_transaction {
            client
                .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .unwrap();
        }
        let interrupted = tokio::time::timeout(
            Duration::from_millis(100),
            client.execute("SELECT SLOW".to_string(), ()),
        )
        .await;
        assert!(interrupted.is_err(), "the response is delayed");
        client.close_query().await.unwrap();
        assert_eq!(client.is_connection_dead(), in_transaction);
        if !in_transaction {
            client.wait_for_mars_idle(Some(5), None).await.unwrap();
            assert_eq!(client.mars_cached_session_count(), 1);
            let (mut next, res) = client
                .execute_request("SELECT 9".to_string(), ())
                .await
                .unwrap();
            assert_eq!(res, StatementResult::Rows);
            assert_eq!(expect_int(&next.next_row().await.unwrap().unwrap()), 9);
            next.close_query().await.unwrap();
            assert_eq!(client.current_database(), "tempdb");

            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            let interrupted = tokio::time::timeout(
                Duration::from_millis(100),
                lease.execute("SELECT SLOW".to_string(), ()),
            )
            .await;
            assert!(interrupted.is_err(), "the response is delayed");
            lease.release();
            client.wait_for_mars_idle(Some(5), None).await.unwrap();
            assert_eq!(client.mars_unparsed_settlements().unwrap().attentions, 2);
            let (mut next, _) = client
                .execute_request("SELECT 9".to_string(), ())
                .await
                .unwrap();
            assert_eq!(expect_int(&next.next_row().await.unwrap().unwrap()), 9);
            next.close_query().await.unwrap();
        }
        let _ = client.close_connection().await;
    }
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let store = store.lock().await;
    for &conn_id in store.all().keys() {
        let smp = store.smp_details(conn_id).unwrap();
        assert!(smp.fins_on_active_requests.is_empty(), "{smp:?}");
        assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    }
}

/// An operation dropped while it waits for the acknowledgement of its own
/// ATTENTION may have read part of it, so no drain can tell where that
/// acknowledgement ends: the connection is retired, not the session closed.
#[tokio::test]
async fn mock_mars_request_dropped_awaiting_its_attention_retires_the_connection() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT SLOW",
            int_rows_response("v", &[1]).with_delay(Duration::from_secs(2)),
        );
        reg.register(
            ATTENTION_DELAY_KEY,
            QueryResponse::select_one().with_delay(Duration::from_secs(2)),
        );
    }
    let client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut request = client.create_request().unwrap();
    let cancel = CancelHandle::new();
    let interrupted = tokio::time::timeout(Duration::from_millis(400), async {
        let cancel_soon = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        };
        let execute = request.execute(
            "SELECT SLOW".to_string(),
            ExecuteOptions {
                cancel: Some(&cancel),
                ..Default::default()
            },
        );
        tokio::join!(execute, cancel_soon).0
    })
    .await;
    assert!(interrupted.is_err(), "the acknowledgement is delayed");
    let smp = wait_for_smp_details(&store, |smp| {
        smp.tds_packets.iter().any(|p| p.packet_type == 0x06)
    })
    .await;
    assert!(smp.fin_sids.is_empty(), "{smp:?}");
    drop(request);
    assert!(client.is_connection_dead());

    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let smp = first_smp_details(&store).await;
    assert!(smp.fin_sids.is_empty(), "{smp:?}");
}

/// A lease whose own cancellation is dropped while it waits for the
/// acknowledgement keeps its response open, but its ATTENTION is outstanding:
/// the acknowledgement of a second one could not be told from the first's, so
/// the connection is retired, not the session cancelled again or closed.
#[tokio::test]
async fn mock_mars_lease_dropped_awaiting_its_cancel_retires_the_connection() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let values: Vec<i32> = (0..100_000).collect();
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT BIG", int_rows_response("v", &values));
        reg.register(
            ATTENTION_DELAY_KEY,
            QueryResponse::select_one().with_delay(Duration::from_millis(800)),
        );
    }
    let client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let handle = client.mars_handle().unwrap();
    let mut lease = handle.acquire_session(false, None, None).await.unwrap();
    assert_eq!(
        lease.execute("SELECT BIG".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    let cancelled = tokio::time::timeout(Duration::from_millis(200), lease.cancel_query(0)).await;
    assert!(cancelled.is_err(), "the acknowledgement is delayed");
    assert!(lease.has_open_batch());
    lease.release();
    assert!(client.is_connection_dead());

    // Past the delayed acknowledgement, where a second ATTENTION would be
    // answered too.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let smp = first_smp_details(&store).await;
    let attentions = smp
        .tds_packets
        .iter()
        .filter(|p| p.packet_type == 0x06)
        .count();
    assert_eq!(attentions, 1, "{smp:?}");
    assert!(smp.fin_sids.is_empty(), "{smp:?}");
}

/// A response whose final DONE arrives in a packet without EOM, followed by a
/// packet carrying only EOM, has ended when that DONE is read: its outputs are
/// kept and its session is cached once the last packet is read, with no
/// ATTENTION and nothing invalidated.
#[tokio::test]
async fn mock_mars_response_ending_in_an_empty_packet_keeps_its_outputs() {
    let (addr, registry, store, shutdown_tx, server_handle) = start_mars_server(SmpMockConfig {
        empty_eom_after_response: true,
        ..Default::default()
    })
    .await;
    {
        let mut reg = registry.lock().await;
        reg.register_with_trailing_info(
            "SELECT 7",
            int_rows_response("v", &[7]),
            vec![mssql_mock_tds::InfoMessage::new(
                50000,
                10,
                "after the rows",
            )],
        );
        reg.set_update_count("UPDATE T SET A = 1", 3);
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let mut request = client.create_request().unwrap();
    assert_eq!(
        request.execute("SELECT 7".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 7);
    assert!(request.next_row().await.unwrap().is_none());
    assert_eq!(request.advance().await.unwrap(), StatementResult::End);
    let messages: Vec<_> = request
        .info_messages()
        .iter()
        .map(|info| info.message.clone())
        .collect();
    assert_eq!(messages, ["after the rows"]);
    client.wait_for_mars_idle(Some(5), None).await.unwrap();
    assert_eq!(client.mars_cached_session_count(), 1);

    assert_eq!(
        client
            .execute("UPDATE T SET A = 1".to_string(), ())
            .await
            .unwrap(),
        StatementResult::NoRows {
            rows_affected: Some(3)
        }
    );
    assert_eq!(client.last_rows_affected(), 3);
    client.wait_for_mars_idle(Some(5), None).await.unwrap();
    assert_eq!(client.mars_cached_session_count(), 1);
    let settled = client.mars_unparsed_settlements().unwrap();
    assert_eq!((settled.tails, settled.attentions), (2, 0));
    assert_eq!(
        client.mars_env_uncertain_and_recovery_disabled(),
        Some((false, false))
    );

    let smp = first_smp_details(&store).await;
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    assert!(smp.fin_sids.is_empty(), "{smp:?}");
    assert_eq!(smp.opened_sids, vec![0]);
    assert!(
        smp.tds_packets.iter().all(|p| p.packet_type != 0x06),
        "{smp:?}"
    );

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Over each way a response can end: EOM with its final DONE, a payload-free
/// EOM packet right after it, or one the server holds back. No transaction
/// request reaches the server while another session's response is unfinished.
#[tokio::test]
async fn mock_mars_shared_transaction_begin_commit_rollback() {
    for config in [
        SmpMockConfig::default(),
        SmpMockConfig {
            empty_eom_after_response: true,
            ..Default::default()
        },
        delayed_tail(Duration::from_millis(100)),
    ] {
        let case = format!(
            "empty EOM {}, delay {:?}",
            config.empty_eom_after_response, config.empty_eom_delay
        );
        let (addr, registry, store, shutdown_tx, server_handle) = start_mars_server(config).await;
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT T", int_rows_response("v", &[5]));
        }

        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        assert!(!client.has_active_transaction());

        client
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
            .await
            .unwrap();
        assert!(client.has_active_transaction());

        let mut r1 = client.create_request().unwrap();
        let mut r2 = client.create_request().unwrap();
        assert!(r1.has_active_transaction());
        assert!(r2.has_active_transaction());

        assert_eq!(
            r1.execute("SELECT T".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(
            r2.execute("SELECT T".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        r1.close_query().await.unwrap();
        r2.close_query().await.unwrap();

        client
            .commit_transaction_shared(None, ())
            .await
            .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert!(!client.has_active_transaction());

        // Also test primary `&mut TdsClient` begin + rollback path on MARS.
        client
            .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
            .await
            .unwrap();
        assert!(client.has_active_transaction());
        client
            .rollback_transaction(None, None)
            .await
            .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert!(!client.has_active_transaction());
        assert_eq!(
            tm_requests_beside_pending(&store).await,
            Vec::<u16>::new(),
            "{case}"
        );

        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
    }
}

#[tokio::test]
async fn mock_mars_non_mars_client_rejects_create_request() {
    let (addr, _reg, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut ctx = mars_context(addr);
    ctx.mars_enabled = false;

    let mut client = connect_client(ctx, addr).await.expect("non-MARS connect");
    assert!(!client.is_mars_enabled());
    assert!(matches!(client.create_request(), Err(Error::UsageError(_))));
    client.close_connection().await.unwrap();

    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_server_fin_after_response_opens_fresh_sid() {
    let cfg = SmpMockConfig {
        server_fin_after_response_on_sid: Some(0),
        ..Default::default()
    };
    let (addr, registry, store, shutdown_tx, server_handle) = start_mars_server(cfg).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows_response("v", &[1]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let (mut r1, _) = client
        .execute_request("SELECT 1".to_string(), ())
        .await
        .unwrap();
    assert_eq!(expect_int(&r1.next_row().await.unwrap().unwrap()), 1);
    r1.close_query().await.unwrap();

    // No client API reports a processed server FIN, and the client cannot
    // avoid reusing a session whose FIN is still in flight; let it arrive.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (mut r2, _) = client
        .execute_request("SELECT 1".to_string(), ())
        .await
        .unwrap();
    assert_eq!(expect_int(&r2.next_row().await.unwrap().unwrap()), 1);
    r2.close_query().await.unwrap();

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;

    let smp = first_smp_details(&store).await;
    assert_eq!(
        smp.smp_syn_count, 2,
        "expected one fresh SYN after server FIN on SID 0"
    );
}

/// A server that closes a session after a response whose last packet it still
/// owes sends that packet before its FIN (`MC-SMP 3.1.5.1.1`: no DATA follows a
/// FIN), so the response's tail settles and the connection stays usable.
#[tokio::test]
async fn mock_mars_server_fin_follows_a_held_final_packet() {
    let cfg = SmpMockConfig {
        server_fin_after_response_on_sid: Some(0),
        empty_eom_after_response: true,
        empty_eom_delay: Some(Duration::from_millis(200)),
        ..Default::default()
    };
    let (addr, registry, _store, shutdown_tx, server_handle) = start_mars_server(cfg).await;
    registry
        .lock()
        .await
        .register("SELECT 1", int_rows_response("v", &[1]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let (mut request, _) = client
        .execute_request("SELECT 1".to_string(), ())
        .await
        .unwrap();
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 1);
    request.close_query().await.unwrap();
    client.wait_for_mars_idle(Some(5), None).await.unwrap();
    assert!(!client.is_connection_dead());
    assert_eq!(client.mars_unparsed_settlements().unwrap().tails, 1);

    let (mut next, _) = client
        .execute_request("SELECT 1".to_string(), ())
        .await
        .unwrap();
    assert_eq!(expect_int(&next.next_row().await.unwrap().unwrap()), 1);
    next.close_query().await.unwrap();
    drop((request, next));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Polls `ready` until it holds; fails after 5 s.
async fn wait_until(ready: impl Fn() -> bool, what: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A shared transaction with a holder request, against a mock that closes the
/// session that answers `SELECT 2` with a server FIN, ending each response
/// with an empty EOM packet if `empty_eom`.
async fn transaction_beside_a_session_the_server_closes(
    empty_eom: bool,
) -> (
    TdsClient,
    TdsRequest,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let cfg = SmpMockConfig {
        empty_eom_after_response: empty_eom,
        ..Default::default()
    };
    let (addr, registry, _store, shutdown_tx, server_handle) = start_mars_server(cfg).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows_response("v", &[1]));
        reg.register("SELECT 2", int_rows_response("v", &[2]));
        reg.fin_session_after("SELECT 2");
    }
    let client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    let mut holder = client.create_request().unwrap();
    holder.execute("SELECT 1".to_string(), ()).await.unwrap();
    (client, holder, shutdown_tx, server_handle)
}

/// After the response ended, the server's FIN leaves nothing unread: the
/// session is closed once the packets framing the response are read, its
/// admission released, and the transaction, environment and session recovery
/// carry on. The COMMIT may find that session still settling and waits for it.
async fn assert_closed_session_settled_cleanly(
    mut client: TdsClient,
    mut holder: TdsRequest,
    shutdown_tx: oneshot::Sender<()>,
    server_handle: tokio::task::JoinHandle<std::io::Result<()>>,
) {
    holder.close_query().await.unwrap();
    drop(holder);
    client.commit_transaction_shared(None, ()).await.unwrap();
    wait_until(
        || client.active_mars_request_count() == 0,
        "every session settled",
    )
    .await;
    assert_eq!(
        client.mars_env_uncertain_and_recovery_disabled(),
        Some((false, false))
    );
    assert!(!client.is_connection_dead());
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_server_fin_after_a_request_read_its_response_closes_cleanly() {
    for (empty_eom, dropped) in [(false, false), (true, false), (false, true), (true, true)] {
        let (client, holder, shutdown_tx, server_handle) =
            transaction_beside_a_session_the_server_closes(empty_eom).await;
        let mut request = client.create_request().unwrap();
        request.execute("SELECT 2".to_string(), ()).await.unwrap();
        assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 2);
        // The FIN follows the response's last packet; the DONE is read after it.
        wait_until(|| request.session_closed_by_server(), "the server's FIN").await;
        let request = if dropped {
            // Read to its end, then dropped without ending the response.
            assert!(request.next_row().await.unwrap().is_none());
            drop(request);
            None
        } else {
            request.close_query().await.unwrap();
            Some(request)
        };
        assert_closed_session_settled_cleanly(client, holder, shutdown_tx, server_handle).await;
        drop(request);
    }
}

#[tokio::test]
async fn mock_mars_server_fin_after_a_primary_command_read_its_response_closes_cleanly() {
    for empty_eom in [false, true] {
        let (mut client, holder, shutdown_tx, server_handle) =
            transaction_beside_a_session_the_server_closes(empty_eom).await;
        client.execute("SELECT 2".to_string(), ()).await.unwrap();
        assert_eq!(expect_int(&client.next_row().await.unwrap().unwrap()), 2);
        wait_until(
            || client.mars_session_closed_by_server(),
            "the server's FIN",
        )
        .await;
        client.close_query().await.unwrap();
        assert_closed_session_settled_cleanly(client, holder, shutdown_tx, server_handle).await;
    }
}

#[tokio::test]
async fn mock_mars_per_sid_cancel_preserves_sibling_requests() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT A", int_rows_response("v", &[1, 2, 3, 4]));
        reg.register("SELECT B", int_rows_response("v", &[10, 20, 30]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let mut r1 = client.create_request().unwrap();
    let mut r2 = client.create_request().unwrap();

    assert_eq!(
        r1.execute("SELECT A".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(
        r2.execute("SELECT B".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&r1.next_row().await.unwrap().unwrap()), 1);
    assert_eq!(expect_int(&r2.next_row().await.unwrap().unwrap()), 10);

    // Cancel / abandon r1 mid-result while r2 stays active on another SID.
    r1.abandon_query(5).await.unwrap();
    assert!(!r1.has_open_batch());

    // Sibling r2 continues reading its remaining rows cleanly with zero disruption.
    assert_eq!(expect_int(&r2.next_row().await.unwrap().unwrap()), 20);
    assert_eq!(expect_int(&r2.next_row().await.unwrap().unwrap()), 30);
    assert!(r2.next_row().await.unwrap().is_none());
    r2.close_query().await.unwrap();

    assert!(!client.is_connection_dead());
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A MARS request cancelled by its command timeout or by its CancelHandle
/// waits for its ATTENTION's acknowledgement (MS-TDS 2.2.1.7) on its own
/// session only: a sibling runs a whole request while that acknowledgement is
/// delayed, and the cancelled request's session is reused once it arrives.
#[tokio::test]
async fn mock_mars_cancelled_request_waits_for_its_acknowledgement_alone() {
    const ACK_DELAY: Duration = Duration::from_millis(1500);
    for by_timeout in [true, false] {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        {
            let mut reg = registry.lock().await;
            reg.register(
                "SELECT SLOW",
                int_rows_response("v", &[1]).with_delay(Duration::from_secs(10)),
            );
            reg.register(
                ATTENTION_DELAY_KEY,
                QueryResponse::select_one().with_delay(ACK_DELAY),
            );
            reg.register("SELECT B", int_rows_response("v", &[10, 20, 30]));
        }
        let client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        let mut cancelled = client.create_request().unwrap();
        let mut sibling = client.create_request().unwrap();
        let cancel = CancelHandle::new();
        let options = if by_timeout {
            ExecuteOptions {
                timeout: Some(1),
                ..Default::default()
            }
        } else {
            ExecuteOptions {
                cancel: Some(&cancel),
                ..Default::default()
            }
        };

        let started = std::time::Instant::now();
        let (result, sibling_done) = tokio::join!(
            cancelled.execute("SELECT SLOW".to_string(), options),
            async {
                if !by_timeout {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    cancel.cancel();
                }
                wait_for_smp_details(&store, |smp| {
                    smp.tds_packets.iter().any(|p| p.packet_type == 0x06)
                })
                .await;
                assert_eq!(
                    sibling.execute("SELECT B".to_string(), ()).await.unwrap(),
                    StatementResult::Rows
                );
                for expected in [10, 20, 30] {
                    assert_eq!(
                        expect_int(&sibling.next_row().await.unwrap().unwrap()),
                        expected
                    );
                }
                assert!(sibling.next_row().await.unwrap().is_none());
                sibling.close_query().await.unwrap();
                started.elapsed()
            }
        );
        let cancelled_after = started.elapsed();
        if by_timeout {
            assert!(matches!(result, Err(Error::TimeoutError(_))), "{result:?}");
        } else {
            assert!(
                matches!(result, Err(Error::OperationCancelledError(_))),
                "{result:?}"
            );
        }
        assert!(
            sibling_done + ACK_DELAY / 2 < cancelled_after,
            "timeout {by_timeout}: the sibling finished at {sibling_done:?}, the cancellation \
             returned at {cancelled_after:?}"
        );

        assert_eq!(
            cancelled.execute("SELECT B".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(
            expect_int(&cancelled.next_row().await.unwrap().unwrap()),
            10
        );
        cancelled.close_query().await.unwrap();
        assert!(!client.is_connection_dead());

        let smp = first_smp_details(&store).await;
        let attentions: Vec<u16> = smp
            .tds_packets
            .iter()
            .filter(|p| p.packet_type == 0x06)
            .map(|p| p.sid)
            .collect();
        assert_eq!(attentions, vec![0], "timeout {by_timeout}");
        assert_eq!(smp.opened_sids, vec![0, 1], "timeout {by_timeout}");
        assert!(smp.fin_sids.is_empty(), "{smp:?}");
        assert!(smp.protocol_violations.is_empty(), "{smp:?}");

        drop((cancelled, sibling));
        drop(client);
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
    }
}

/// Closing the primary client while it still reads a response closes the
/// connection gracefully: the running session gets its FIN before the stream
/// shuts down, as every session does, rather than the connection being retired
/// and the stream aborted.
#[tokio::test]
async fn mock_mars_primary_closed_mid_response_closes_gracefully() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let values: Vec<i32> = (0..20_000).collect();
    registry
        .lock()
        .await
        .register("SELECT MANY", int_rows_response("v", &values));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    assert_eq!(
        client.execute("SELECT MANY".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&client.next_row().await.unwrap().unwrap()), 0);

    client.close_connection().await.unwrap();

    let smp = wait_for_smp_details(&store, |smp| !smp.fin_sids.is_empty()).await;
    assert_eq!(smp.fin_sids, smp.opened_sids, "{smp:?}");
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A cancellation the server does not acknowledge within its bound retires the
/// connection while the request that sent it is still held: its session can no
/// longer be settled, and the other sessions must not wait, on a connection
/// that may be stalled, until that request lets the session go.
#[tokio::test]
async fn mock_mars_unacknowledged_cancellation_retires_the_connection_while_its_request_is_held() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT SLOW",
            int_rows_response("v", &[1]).with_delay(Duration::from_secs(10)),
        );
        reg.register(
            ATTENTION_DELAY_KEY,
            QueryResponse::select_one().with_delay(Duration::from_secs(5)),
        );
        reg.register("SELECT B", int_rows_response("v", &[10]));
    }
    let client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut cancelled = client.create_request().unwrap();
    let mut cancel = CancelHandle::new();
    cancel.set_cancel_timeout_secs(1);
    let (result, ()) = tokio::join!(
        cancelled.execute(
            "SELECT SLOW".to_string(),
            ExecuteOptions {
                cancel: Some(&cancel),
                ..Default::default()
            },
        ),
        async {
            wait_for_smp_details(&store, |smp| {
                smp.tds_packets.iter().any(|p| p.packet_type == 0x01)
            })
            .await;
            cancel.cancel();
        }
    );
    assert!(
        matches!(result, Err(Error::OperationCancelledError(_))),
        "{result:?}"
    );

    wait_until(|| client.is_connection_dead(), "the connection is retired").await;
    wait_until(
        || cancelled.is_connection_dead(),
        "the held request sees the connection retired",
    )
    .await;
    let started = std::time::Instant::now();
    let sibling = async {
        let mut sibling = client.create_request()?;
        sibling.execute("SELECT B".to_string(), ()).await
    }
    .await;
    assert!(
        matches!(sibling, Err(Error::ConnectionClosed(_))),
        "{sibling:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    let smp = first_smp_details(&store).await;
    assert!(smp.fin_sids.is_empty(), "retired, not closed: {smp:?}");

    drop(cancelled);
    drop(client);
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_dirty_drop_in_active_transaction_fails_closed() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT IN_TXN", int_rows_response("v", &[1, 2, 3]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    assert!(client.has_active_transaction());

    {
        let mut req = client.create_request().unwrap();
        assert_eq!(
            req.execute("SELECT IN_TXN".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        // Drop unread TdsRequest while explicit transaction is open -> MUST fail closed!
    }

    assert!(client.is_connection_dead());
    assert!(client.create_request().is_err());

    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_fatal_error_severity_20_retires_connection() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT FATAL",
            QueryResponse::error_only(mssql_mock_tds::TerminalError {
                number: 50000,
                severity: 20,
                message: "Simulated fatal error".to_string(),
            }),
        );
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut req = client.create_request().unwrap();
    let err = req
        .execute("SELECT FATAL".to_string(), ())
        .await
        .expect_err("fatal server error must fail");
    assert!(matches!(err, Error::SqlServerError { .. }));
    assert!(client.is_connection_dead());

    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_reset_connection_skip_tran_preserves_transaction() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows_response("v", &[1]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    assert!(client.has_active_transaction());

    // RESETCONNECTIONSKIPTRAN keeps active transaction descriptor intact.
    client.try_prepare_reset_connection(true).unwrap();
    assert!(client.has_active_transaction());
    assert!(client.reset_pending());

    let (mut carrier, res) = client
        .execute_request("SELECT 1".to_string(), ())
        .await
        .unwrap();
    assert_eq!(res, StatementResult::Rows);
    assert_eq!(expect_int(&carrier.next_row().await.unwrap().unwrap()), 1);
    carrier.close_query().await.unwrap();

    assert!(!client.reset_pending());
    assert!(client.has_active_transaction());

    let smp = first_smp_details(&store).await;
    assert_eq!(smp.reset_connection_count, 1);
    assert_eq!(reset_bits(&smp), vec![0x10], "RESETCONNECTIONSKIPTRAN");

    client.commit_transaction_shared(None, ()).await.unwrap();
    assert!(!client.has_active_transaction());
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A transaction request admitted behind a reset carrier must not hold the
/// transaction barrier while it waits: the carrier needs the barrier to send.
#[tokio::test]
async fn mock_mars_transaction_request_admits_before_locking_out_a_reset_carrier() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry
        .lock()
        .await
        .register("SELECT 1", int_rows_response("v", &[1]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();
    let handle = client.mars_handle().unwrap();
    let mut carrier = handle.acquire_session(false, None, None).await.unwrap();
    {
        let begin =
            client.begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ());
        tokio::pin!(begin);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut begin)
                .await
                .is_err(),
            "BEGIN waits for the reset"
        );
        let sent = tokio::time::timeout(
            Duration::from_secs(5),
            carrier.execute("SELECT 1".into(), ()),
        )
        .await;
        assert!(matches!(sent, Ok(Ok(StatementResult::Rows))), "{sent:?}");
        carrier.close_query().await.unwrap();
        carrier.sync_post_token_state();
        tokio::time::timeout(Duration::from_secs(5), begin)
            .await
            .expect("BEGIN completes once the reset is acknowledged")
            .unwrap();
    }

    let smp = first_smp_details(&store).await;
    assert_eq!(reset_bits(&smp), vec![0x08]);
    let types: Vec<u8> = stamped_descriptors(&smp).iter().map(|(t, _)| *t).collect();
    assert_eq!(types, [0x01, 0x0E], "the carrier's batch, then BEGIN");

    drop(carrier);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// The primary acknowledges a reset it carried as soon as the token arrives, so
/// a request on the same task runs while the primary's batch is still open.
#[tokio::test]
async fn mock_mars_primary_acknowledges_its_reset_before_draining() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT ROWS", int_rows_response("v", &[1, 2, 3]));
        reg.register("SELECT 2", int_rows_response("v", &[2]));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();
    client.execute("SELECT ROWS".to_string(), ()).await.unwrap();
    assert_eq!(expect_int(&client.next_row().await.unwrap().unwrap()), 1);

    let mut request = client.create_request().unwrap();
    let ran = tokio::time::timeout(
        Duration::from_secs(5),
        request.execute("SELECT 2".into(), ()),
    )
    .await;
    assert!(matches!(ran, Ok(Ok(StatementResult::Rows))), "{ran:?}");
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 2);
    request.close_query().await.unwrap();
    client.close_query().await.unwrap();
    assert!(!client.reset_pending());

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Admission behind a reset carrier is part of the command, so the command's
/// timeout bounds it.
#[tokio::test]
async fn mock_mars_admission_behind_a_reset_honours_the_command_timeout() {
    let carrier_delay = Duration::from_secs(3);
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT CARRY",
            int_rows_response("v", &[100]).with_delay(carrier_delay),
        );
        reg.register("SELECT WAIT", int_rows_response("v", &[200]));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();
    let mut carrier = client.create_request().unwrap();
    let mut waiter = client.create_request().unwrap();

    let started = std::time::Instant::now();
    let (carried, waited) = tokio::join!(carrier.execute("SELECT CARRY".to_string(), ()), async {
        let result = waiter
            .execute(
                "SELECT WAIT".to_string(),
                ExecuteOptions {
                    timeout: Some(1),
                    ..Default::default()
                },
            )
            .await;
        (result, started.elapsed())
    },);
    carried.unwrap();
    let (result, elapsed) = waited;
    assert!(matches!(result, Err(Error::TimeoutError(_))), "{result:?}");
    assert!(
        elapsed >= Duration::from_secs(1) && elapsed < carrier_delay,
        "{elapsed:?}"
    );

    carrier.close_query().await.unwrap();
    drop((carrier, waiter));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A server error on a transaction request that carried an acknowledged reset
/// costs only that request: the reset settles and the session is reused.
#[tokio::test]
async fn mock_mars_failed_transaction_request_settles_its_reset_and_session() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            mssql_mock_tds::TM_COMMIT_ERROR_KEY,
            QueryResponse::new(Vec::new(), Vec::new()),
        );
        reg.register("SELECT 1", int_rows_response("v", &[1]));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();

    let error = client
        .commit_transaction_shared(None, ())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::SqlServerError { diagnostics }
            if diagnostics.errors.iter().any(|e| e.number == 3902)),
        "{error:?}"
    );
    assert!(!client.reset_pending());
    let mut request = client.create_request().unwrap();
    request.execute("SELECT 1".to_string(), ()).await.unwrap();
    request.close_query().await.unwrap();

    let smp = first_smp_details(&store).await;
    assert_eq!(reset_bits(&smp), vec![0x08], "the COMMIT carried the reset");
    assert_eq!(smp.opened_sids, vec![0], "the COMMIT's session was reused");

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A transaction request runs on a session of its own that goes back to the
/// cache, so the INFO the server sent with its response must be handed to the
/// client that issued it — failed or not, and replacing the last command's, as
/// on a plain connection.
#[tokio::test]
async fn mock_mars_primary_transaction_requests_keep_their_info_messages() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let tm_info = |message: &str| {
        QueryResponse::new(Vec::new(), Vec::new())
            .with_info_tokens(vec![mssql_mock_tds::InfoMessage::new(50001, 10, message)])
    };
    registry
        .lock()
        .await
        .register(mssql_mock_tds::TM_INFO_KEY, tm_info("on begin"));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let messages = |client: &TdsClient| -> Vec<String> {
        client
            .info_messages()
            .iter()
            .map(|info| info.message.clone())
            .collect()
    };

    client
        .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
        .await
        .unwrap();
    assert_eq!(messages(&client), ["on begin"]);

    {
        let mut reg = registry.lock().await;
        reg.register(mssql_mock_tds::TM_INFO_KEY, tm_info("on failed commit"));
        reg.register(
            mssql_mock_tds::TM_COMMIT_ERROR_KEY,
            QueryResponse::new(Vec::new(), Vec::new()),
        );
    }
    let error = client.commit_transaction(None, None).await.unwrap_err();
    assert!(
        matches!(&error, Error::SqlServerError { diagnostics }
            if diagnostics.errors.iter().any(|e| e.number == 3902)),
        "{error:?}"
    );
    assert_eq!(messages(&client), ["on failed commit"]);

    registry.lock().await.register(
        mssql_mock_tds::TM_INFO_KEY,
        QueryResponse::new(Vec::new(), Vec::new()),
    );
    client.rollback_transaction(None, None).await.unwrap();
    assert!(messages(&client).is_empty(), "{:?}", messages(&client));

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A request that begins a shared transaction reports the INFO that came with
/// the response, beside whatever its last statement left.
#[tokio::test]
async fn mock_mars_request_begin_transaction_keeps_its_info_messages() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry.lock().await.register(
        mssql_mock_tds::TM_INFO_KEY,
        QueryResponse::new(Vec::new(), Vec::new()).with_info_tokens(vec![
            mssql_mock_tds::InfoMessage::new(50001, 10, "on begin"),
        ]),
    );
    let client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut request = client.create_request().unwrap();

    request
        .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    let messages: Vec<_> = request
        .info_messages()
        .iter()
        .map(|info| info.message.clone())
        .collect();
    assert_eq!(messages, ["on begin"]);
    assert!(client.has_active_transaction());

    drop(request);
    let mut client = client;
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A COMMIT whose future is dropped after the server received it may have ended
/// the transaction unseen, so the connection is retired.
#[tokio::test]
async fn mock_mars_transaction_request_dropped_after_send_retires_the_connection() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry.lock().await.register(
        mssql_mock_tds::TM_COMMIT_DELAY_KEY,
        QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(5)),
    );
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();

    let commit = client.commit_transaction_shared(None, ());
    let reached = async {
        wait_for_smp_details(&store, |smp| {
            smp.tds_packets
                .iter()
                .filter(|p| p.packet_type == 0x0E)
                .count()
                == 2
        })
        .await
    };
    tokio::select! {
        result = commit => panic!("COMMIT finished despite its delayed response: {result:?}"),
        _ = reached => {}
    }

    assert!(
        matches!(client.create_request(), Err(Error::ConnectionClosed(_))),
        "the connection is retired"
    );

    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A transaction manager request holds the transaction barrier for its whole
/// exchange. A request waiting for it to stamp its own transaction descriptor
/// stays within its timeout and cancellation, even behind a transaction
/// request that has neither.
#[tokio::test]
async fn mock_mars_request_behind_a_transaction_request_keeps_its_own_bounds() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            mssql_mock_tds::TM_BEGIN_DELAY_KEY,
            QueryResponse::select_one().with_delay(Duration::from_secs(10)),
        );
        reg.register("SELECT B", int_rows_response("v", &[10]));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut timed = client.create_request().unwrap();
    let mut cancelled = client.create_request().unwrap();
    let cancel = CancelHandle::new();

    let begin = client.begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ());
    let siblings = async {
        wait_for_smp_details(&store, |smp| {
            smp.tds_packets.iter().any(|p| p.packet_type == 0x0E)
        })
        .await;
        let started = std::time::Instant::now();
        let timed_out = timed
            .execute(
                "SELECT B".to_string(),
                ExecuteOptions {
                    timeout: Some(1),
                    ..Default::default()
                },
            )
            .await;
        let timed_after = started.elapsed();
        let started = std::time::Instant::now();
        let cancel_soon = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        };
        let (cancelled_result, ()) = tokio::join!(
            cancelled.execute(
                "SELECT B".to_string(),
                ExecuteOptions {
                    cancel: Some(&cancel),
                    ..Default::default()
                },
            ),
            cancel_soon
        );
        (timed_out, timed_after, cancelled_result, started.elapsed())
    };
    tokio::select! {
        result = begin => panic!("BEGIN finished despite its delayed response: {result:?}"),
        (timed_out, timed_after, cancelled_result, cancelled_after) = siblings => {
            assert!(matches!(timed_out, Err(Error::TimeoutError(_))), "{timed_out:?}");
            assert!(timed_after < Duration::from_secs(3), "{timed_after:?}");
            assert!(
                matches!(cancelled_result, Err(Error::OperationCancelledError(_))),
                "{cancelled_result:?}"
            );
            assert!(cancelled_after < Duration::from_secs(2), "{cancelled_after:?}");
        }
    }
    let smp = first_smp_details(&store).await;
    assert!(
        !smp.tds_packets.iter().any(|p| p.packet_type == 0x01),
        "neither waiting request sent its batch: {smp:?}"
    );

    drop((timed, cancelled));
    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A COMMIT dropped while it still waits for the transaction barrier has sent
/// nothing, so the connection stays usable.
#[tokio::test]
async fn mock_mars_transaction_request_dropped_before_send_keeps_the_connection() {
    use mssql_tds::connection::tds_client::StreamedParamStatus;
    use mssql_tds::message::parameters::rpc_parameters::{
        RpcParameter, StatusFlags, StreamedSqlType,
    };

    let (addr, _registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    let mut request = client.create_request().unwrap();
    let value = RpcParameter::data_at_exec(
        Some("@v".to_string()),
        StatusFlags::NONE,
        StreamedSqlType::VarBinaryMax,
    );
    let status = request
        .begin_sp_executesql("SELECT @v".to_string(), vec![value], ())
        .await
        .unwrap();
    assert!(matches!(status, StreamedParamStatus::NeedData { .. }));

    let waited = tokio::time::timeout(
        Duration::from_millis(200),
        client.commit_transaction_shared(None, ()),
    )
    .await;
    assert!(waited.is_err(), "COMMIT waits for the parked request");
    request.write_streamed_chunk(&[1, 2, 3]).await.unwrap();
    request.end_streamed_param().await.unwrap();
    client.commit_transaction_shared(None, ()).await.unwrap();

    let commits = first_smp_details(&store)
        .await
        .tds_packets
        .iter()
        .filter(|p| p.packet_type == 0x0E)
        .count();
    assert_eq!(commits, 2, "BEGIN and one COMMIT");

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Time spent waiting for admission comes out of the command's budget, so a
/// command admitted late has only what is left of its timeout to run. Budgets
/// are charged in whole elapsed seconds.
#[tokio::test]
async fn mock_mars_admission_wait_is_charged_to_the_command_timeout() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT CARRY",
            int_rows_response("v", &[100]).with_delay(Duration::from_secs(2)),
        );
        reg.register(
            "SELECT SLOW",
            int_rows_response("v", &[200]).with_delay(Duration::from_secs(2)),
        );
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();
    let mut carrier = client.create_request().unwrap();
    let mut late = client.create_request().unwrap();

    // Admitted after 2 s of a 3 s budget, the query has 1 s for a 2 s answer.
    let started = std::time::Instant::now();
    let (carried, waited) = tokio::join!(carrier.execute("SELECT CARRY".to_string(), ()), async {
        let result = late
            .execute(
                "SELECT SLOW".to_string(),
                ExecuteOptions {
                    timeout: Some(3),
                    ..Default::default()
                },
            )
            .await;
        (result, started.elapsed())
    },);
    carried.unwrap();
    let (result, elapsed) = waited;
    assert!(matches!(result, Err(Error::TimeoutError(_))), "{result:?}");
    assert!(elapsed < Duration::from_millis(3800), "{elapsed:?}");

    carrier.close_query().await.unwrap();
    drop((carrier, late));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

const ENV_PROBE: &str = "SELECT DB_NAME(), @@LANGUAGE, CAST(NULL AS varchar(1))";

/// `Japanese_CI_AS`, which the mock's login does not report.
const JAPANESE_CI_AS: [u8; 5] = [0x11, 0x04, 0xD0, 0x00, 0x00];

fn env_probe_response(database: &str, language: &str) -> QueryResponse {
    let collation = ColumnDefinition::new("", SqlDataType::NVarChar).collation;
    env_probe_response_in(database, language, collation)
}

/// The probe's answer from a database whose default collation is `collation`,
/// which the third column's metadata carries.
fn env_probe_response_in(database: &str, language: &str, collation: [u8; 5]) -> QueryResponse {
    QueryResponse::new(
        vec![
            ColumnDefinition::new("", SqlDataType::NVarChar),
            ColumnDefinition::new("", SqlDataType::NVarChar),
            ColumnDefinition {
                collation,
                ..ColumnDefinition::new("", SqlDataType::NVarChar)
            },
        ],
        vec![Row::new(vec![
            ColumnValue::NVarChar(database.to_string()),
            ColumnValue::NVarChar(language.to_string()),
            ColumnValue::NVarChar(String::new()),
        ])],
    )
}

fn sql_batches(smp: &mssql_mock_tds::SmpConnectionDetails) -> usize {
    smp.tds_packets
        .iter()
        .filter(|packet| packet.packet_type == 0x01)
        .count()
}

/// Two batches whose database changes overlap leave the database unknown: the
/// order their answers are read in does not show which one the server applied
/// last. Until a request admitted alone asks the server, the change read last
/// is what the client reports.
async fn overlap_database_changes(
    client: &mut TdsClient,
    registry: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::QueryRegistry>>,
) {
    {
        let mut reg = registry.lock().await;
        for database in ["A_DB", "B_DB"] {
            let sql = format!("USE {database}; SELECT 1");
            reg.register(&sql, int_rows_response("v", &[1]));
            reg.set_database_change(sql, database);
        }
    }
    let mut first = client.create_request().unwrap();
    let mut second = client.create_request().unwrap();
    for (request, database) in [(&mut first, "A_DB"), (&mut second, "B_DB")] {
        let result = request
            .execute(format!("USE {database}; SELECT 1"), ())
            .await
            .unwrap();
        assert_eq!(result, StatementResult::Rows);
    }
    first.close_query().await.unwrap();
    second.close_query().await.unwrap();
    assert_eq!(client.current_database(), "B_DB");
}

#[tokio::test]
async fn mock_mars_uncertain_environment_is_resynced_before_the_next_request() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let login_collation = client.get_collation();
    overlap_database_changes(&mut client, &registry).await;
    registry.lock().await.register(
        ENV_PROBE,
        env_probe_response_in("A_DB", "Deutsch", JAPANESE_CI_AS),
    );

    let mut next = client.create_request().unwrap();
    next.execute("SELECT 2".to_string(), ()).await.unwrap();
    next.close_query().await.unwrap();
    assert_eq!(client.current_database(), "A_DB");
    assert_eq!(client.current_language(), "Deutsch");
    // The database the resync found brings its own collation.
    let resynced = SqlCollation::try_from(&JAPANESE_CI_AS[..]).unwrap();
    assert_ne!(resynced, login_collation);
    assert_eq!(client.get_collation(), resynced);

    drop(next);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// The resync is part of the command that needs it: its query ends with the
/// command's timeout or cancellation, and the connection stays usable.
/// Commands admitted while it runs do not wait for it.
#[tokio::test]
async fn mock_mars_environment_resync_is_bounded_by_the_command() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    overlap_database_changes(&mut client, &registry).await;
    registry.lock().await.register(
        ENV_PROBE,
        env_probe_response("A_DB", "us_english").with_delay(Duration::from_secs(3)),
    );

    let started = std::time::Instant::now();
    let result = client
        .execute("SELECT 2".to_string(), timeout_after(1))
        .await;
    let elapsed = started.elapsed();
    assert!(matches!(result, Err(Error::TimeoutError(_))), "{result:?}");
    assert!(elapsed < Duration::from_millis(2500), "{elapsed:?}");

    let handle = client.mars_handle().unwrap();
    let mut probing = client.create_request().unwrap();
    let mut beside = client.create_request().unwrap();
    let cancel = CancelHandle::new();
    let probes = sql_batches(&first_smp_details(&store).await);
    let (result, ()) = tokio::join!(
        probing.execute(
            "SELECT 2".to_string(),
            ExecuteOptions {
                cancel: Some(&cancel),
                ..Default::default()
            },
        ),
        async {
            wait_for_smp_details(&store, |smp| sql_batches(smp) > probes).await;
            cancel.cancel();
        },
    );
    assert!(
        matches!(result, Err(Error::OperationCancelledError(_))),
        "{result:?}"
    );
    assert_eq!(client.current_database(), "B_DB");

    let probes = sql_batches(&first_smp_details(&store).await);
    let (probed, (ran_beside, leased, elapsed)) =
        tokio::join!(probing.execute("SELECT 2".to_string(), ()), async {
            wait_for_smp_details(&store, |smp| sql_batches(smp) > probes).await;
            let started = std::time::Instant::now();
            let ran_beside = beside.execute("SELECT 3".to_string(), ()).await;
            let leased = handle.acquire_session(false, Some(1), None).await;
            (ran_beside, leased, started.elapsed())
        });
    probed.unwrap();
    ran_beside.unwrap();
    drop(leased.unwrap());
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    assert_eq!(client.current_database(), "A_DB");

    probing.close_query().await.unwrap();
    beside.close_query().await.unwrap();
    drop((probing, beside));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A database change made while a resync's query runs makes its answer stale,
/// so the answer is not published and the next command resyncs again.
#[tokio::test]
async fn mock_mars_environment_resync_discards_an_answer_made_stale_meanwhile() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    overlap_database_changes(&mut client, &registry).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            ENV_PROBE,
            env_probe_response("A_DB", "us_english").with_delay(Duration::from_secs(1)),
        );
        reg.set_database_change("USE C_DB", "C_DB");
    }

    let mut probing = client.create_request().unwrap();
    let mut changing = client.create_request().unwrap();
    let probes = sql_batches(&first_smp_details(&store).await);
    let (probed, ()) = tokio::join!(probing.execute("SELECT 2".to_string(), ()), async {
        wait_for_smp_details(&store, |smp| sql_batches(smp) > probes).await;
        changing.execute("USE C_DB".to_string(), ()).await.unwrap();
        changing.close_query().await.unwrap();
    });
    probed.unwrap();
    probing.close_query().await.unwrap();
    assert_eq!(client.current_database(), "C_DB");

    // Only a second resync can report D_DB.
    registry
        .lock()
        .await
        .register(ENV_PROBE, env_probe_response("D_DB", "us_english"));
    probing.execute("SELECT 3".to_string(), ()).await.unwrap();
    probing.close_query().await.unwrap();
    assert_eq!(client.current_database(), "D_DB");

    drop((probing, changing));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// SQL Server copies a MARS request's whole environment back when the request
/// ends, so a request whose interval overlaps a change's may undo it: one
/// running when the change's request is admitted, or one admitted after it,
/// even if that one is read to its end first. The change is reported until a
/// request admitted alone asks the server; one admitted while another runs does
/// not ask, since that one could still undo the answer.
#[tokio::test]
async fn mock_mars_change_beside_a_running_request_is_resynced_once_alone() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let use_then_rows = "USE tempdb; SELECT RUNNING";
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT RUNNING", int_rows_response("v", &[1, 2]));
        reg.set_database_change("USE tempdb", "tempdb");
        reg.register(use_then_rows, int_rows_response("v", &[1, 2]));
        reg.set_database_change(use_then_rows, "tempdb");
        reg.register(ENV_PROBE, env_probe_response("master", "us_english"));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let mut running = client.create_request().unwrap();
    assert_eq!(
        running
            .execute("SELECT RUNNING".to_string(), ())
            .await
            .unwrap(),
        StatementResult::Rows
    );
    let mut beside = client.create_request().unwrap();
    beside.execute("USE tempdb".to_string(), ()).await.unwrap();
    beside.close_query().await.unwrap();
    assert_eq!(client.current_database(), "tempdb");

    let batches = sql_batches(&first_smp_details(&store).await);
    beside.execute("SELECT 1".to_string(), ()).await.unwrap();
    beside.close_query().await.unwrap();
    assert_eq!(sql_batches(&first_smp_details(&store).await), batches + 1);
    assert_eq!(client.current_database(), "tempdb");

    running.close_query().await.unwrap();
    beside.execute("SELECT 1".to_string(), ()).await.unwrap();
    beside.close_query().await.unwrap();
    assert_eq!(sql_batches(&first_smp_details(&store).await), batches + 3);
    assert_eq!(client.current_database(), "master");

    // Admitted alone, the change's request ends after one admitted beside it.
    assert_eq!(
        running
            .execute(use_then_rows.to_string(), ())
            .await
            .unwrap(),
        StatementResult::Rows
    );
    beside.execute("SELECT 1".to_string(), ()).await.unwrap();
    beside.close_query().await.unwrap();
    running.close_query().await.unwrap();
    assert_eq!(client.current_database(), "tempdb");
    beside.execute("SELECT 1".to_string(), ()).await.unwrap();
    beside.close_query().await.unwrap();
    assert_eq!(client.current_database(), "master");

    drop((running, beside));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A batch publishes only the settings it changed: the rest of its copy of
/// the environment predates a change another request published meanwhile.
#[tokio::test]
async fn mock_mars_batch_publishes_only_the_settings_it_changed() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let set_language = "SET LANGUAGE Deutsch; SELECT 1";
    {
        let mut reg = registry.lock().await;
        reg.register(set_language, int_rows_response("v", &[1]));
        reg.set_language_change(set_language, "Deutsch");
        reg.set_database_change("USE tempdb", "tempdb");
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let mut language = client.create_request().unwrap();
    assert_eq!(
        language
            .execute(set_language.to_string(), ())
            .await
            .unwrap(),
        StatementResult::Rows
    );
    let mut database = client.create_request().unwrap();
    database
        .execute("USE tempdb".to_string(), ())
        .await
        .unwrap();
    database.close_query().await.unwrap();
    language.close_query().await.unwrap();
    assert_eq!(client.current_database(), "tempdb");
    assert_eq!(client.current_language(), "Deutsch");

    drop((language, database));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A change no other request overlapped is final, however its request was
/// admitted: nothing asks the server.
#[tokio::test]
async fn mock_mars_isolated_changes_are_final() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        for database in ["A_DB", "B_DB", "C_DB", "D_DB", "E_DB"] {
            reg.set_database_change(format!("USE {database}"), database);
        }
        reg.register(ENV_PROBE, env_probe_response("WRONG", "WRONG"));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let handle = client.mars_handle().unwrap();

    client.execute("USE A_DB".to_string(), ()).await.unwrap();
    client.close_query().await.unwrap();
    assert_eq!(client.current_database(), "A_DB");

    let mut request = client.create_request().unwrap();
    request.execute("USE B_DB".to_string(), ()).await.unwrap();
    request.close_query().await.unwrap();
    assert_eq!(client.current_database(), "B_DB");

    let mut lease = handle
        .try_acquire_session_now()
        .unwrap()
        .expect("nothing to resync");
    lease.execute("USE C_DB".to_string(), ()).await.unwrap();
    lease.close_query().await.unwrap();
    lease.release();
    assert_eq!(client.current_database(), "C_DB");

    let mut lease = handle.acquire_session(false, None, None).await.unwrap();
    lease.execute("USE D_DB".to_string(), ()).await.unwrap();
    lease.close_query().await.unwrap();
    lease.release();
    assert_eq!(client.current_database(), "D_DB");

    // Admitted as the carrier of an armed reset.
    client.try_prepare_reset_connection(false).unwrap();
    let mut after_reset = client.create_request().unwrap();
    after_reset
        .execute("USE E_DB".to_string(), ())
        .await
        .unwrap();
    after_reset.close_query().await.unwrap();
    assert_eq!(client.current_database(), "E_DB");

    assert_eq!(sql_batches(&first_smp_details(&store).await), 5);

    drop((request, after_reset));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Inside a transaction an uncertain environment stays uncertain instead of
/// being asked for outside it, and the connection stays usable; the first
/// request admitted alone after the transaction asks the server.
#[tokio::test]
async fn mock_mars_uncertain_environment_waits_for_the_transaction_to_end() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry
        .lock()
        .await
        .register(ENV_PROBE, env_probe_response("A_DB", "us_english"));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    overlap_database_changes(&mut client, &registry).await;

    let batches = sql_batches(&first_smp_details(&store).await);
    let mut inside = client.create_request().unwrap();
    inside.execute("SELECT 1".to_string(), ()).await.unwrap();
    inside.close_query().await.unwrap();
    assert!(client.has_active_transaction());
    assert!(!client.is_connection_dead());
    assert_eq!(client.current_database(), "B_DB");
    assert_eq!(sql_batches(&first_smp_details(&store).await), batches + 1);

    client.commit_transaction_shared(None, ()).await.unwrap();
    inside.execute("SELECT 1".to_string(), ()).await.unwrap();
    inside.close_query().await.unwrap();
    assert_eq!(client.current_database(), "A_DB");

    drop(inside);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Transaction manager `BEGIN` requests (`MS-TDS 2.2.6.9`) the server received.
async fn tm_begins(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) -> usize {
    store
        .lock()
        .await
        .all()
        .values()
        .flat_map(|info| info.transaction_manager_requests.iter())
        .filter(|(kind, _)| *kind == mssql_mock_tds::protocol::TM_BEGIN_XACT)
        .count()
}

/// Sessions beginning a transaction unless one is active, at the same time,
/// begin one between them: each checks once it holds the transaction lock, so
/// the one that waited for the lock finds the other's transaction.
#[tokio::test]
async fn mock_mars_concurrent_begins_if_none_begin_one_transaction() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry.lock().await.register(
        mssql_mock_tds::TM_BEGIN_DELAY_KEY,
        QueryResponse::select_one().with_delay(Duration::from_millis(300)),
    );
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let handle = client.mars_handle().unwrap();
    let mut first = handle.acquire_session(false, None, None).await.unwrap();
    let mut second = handle.acquire_session(false, None, None).await.unwrap();

    let (a, b) = tokio::join!(
        first.begin_transaction_if_none(TransactionIsolationLevel::NoChange, None, ()),
        second.begin_transaction_if_none(TransactionIsolationLevel::NoChange, None, ()),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!([a, b].iter().filter(|&&began| began).count(), 1);
    assert_eq!(
        (
            first.last_transaction_request_began(),
            second.last_transaction_request_began()
        ),
        (a, b)
    );
    assert_eq!(tm_begins(&store).await, 1);
    assert!(first.has_active_transaction() && second.has_active_transaction());
    // A later request that sends nothing clears the report.
    let began = if a { &mut first } else { &mut second };
    assert!(
        !began
            .begin_transaction_if_none(TransactionIsolationLevel::NoChange, None, ())
            .await
            .unwrap()
    );
    assert!(!began.last_transaction_request_began());
    first.commit_transaction(None, None).await.unwrap();

    // The primary client's requests take the same lock.
    let (a, b) = tokio::join!(
        client.begin_transaction_if_none(TransactionIsolationLevel::NoChange, None, ()),
        second.begin_transaction_if_none(TransactionIsolationLevel::NoChange, None, ()),
    );
    assert_eq!(
        [a.unwrap(), b.unwrap()]
            .iter()
            .filter(|&&began| began)
            .count(),
        1
    );
    assert_eq!(tm_begins(&store).await, 2);
    assert!(
        !client
            .begin_transaction_if_none(TransactionIsolationLevel::NoChange, None, ())
            .await
            .unwrap()
    );
    assert_eq!(tm_begins(&store).await, 2);
    client.commit_transaction(None, None).await.unwrap();

    first.release();
    second.release();
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// `TdsRequest` handles beginning a transaction unless one is active, at the
/// same time, begin one between them, as sessions do.
#[tokio::test]
async fn mock_mars_concurrent_request_begins_if_none_begin_one_transaction() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry.lock().await.register(
        mssql_mock_tds::TM_BEGIN_DELAY_KEY,
        QueryResponse::select_one().with_delay(Duration::from_millis(300)),
    );
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut first = client.create_request().unwrap();
    let mut second = client.create_request().unwrap();

    let (a, b) = tokio::join!(
        first.begin_transaction_if_none(TransactionIsolationLevel::NoChange, None, ()),
        second.begin_transaction_if_none(TransactionIsolationLevel::NoChange, None, ()),
    );
    assert_eq!(
        [a.unwrap(), b.unwrap()]
            .iter()
            .filter(|&&began| began)
            .count(),
        1
    );
    assert_eq!(tm_begins(&store).await, 1);
    assert!(first.has_active_transaction() && second.has_active_transaction());
    assert!(
        !first
            .begin_transaction_if_none(TransactionIsolationLevel::NoChange, None, ())
            .await
            .unwrap()
    );
    assert_eq!(tm_begins(&store).await, 1);
    client.commit_transaction(None, None).await.unwrap();
    assert!(!second.has_active_transaction());

    drop(first);
    drop(second);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// What one login does with a [`ScriptedCredential`].
#[derive(Clone, Copy)]
enum LoginStep {
    Fail(fn() -> Error),
    /// Waits forever, after waking `ScriptedCredential::blocked`.
    Block,
}

/// Token credential whose logins follow `script` (the first login is the
/// connection's own); logins past its end succeed.
#[derive(Clone)]
struct ScriptedCredential {
    logins: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    script: std::sync::Arc<Vec<Option<LoginStep>>>,
    blocked: std::sync::Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl mssql_tds::connection::client_context::EntraIdTokenFactory for ScriptedCredential {
    async fn create_token(
        &self,
        _spn: String,
        _sts_url: String,
        _auth_method: mssql_tds::connection::client_context::TdsAuthenticationMethod,
    ) -> mssql_tds::core::TdsResult<Vec<u8>> {
        let login = self
            .logins
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match self.script.get(login).copied().flatten() {
            None => Ok("token".encode_utf16().flat_map(u16::to_le_bytes).collect()),
            Some(LoginStep::Fail(error)) => Err(error()),
            Some(LoginStep::Block) => {
                self.blocked.notify_one();
                std::future::pending().await
            }
        }
    }
}

/// MARS session recovery runs the plain connection's retry policy: transient
/// login failures are retried within `connect_retry_count`, while cancellation
/// and other failures end the recovery at once. A recovery that did not
/// succeed, including one whose future was dropped, leaves the connection for
/// the next request to recover.
#[tokio::test]
async fn mock_mars_recovery_follows_the_plain_reconnect_policy() {
    use mssql_tds::connection::client_context::TdsAuthenticationMethod;

    #[derive(Clone, Copy, Debug)]
    enum Interrupt {
        None,
        Cancel,
        Drop,
    }
    fn transient() -> Error {
        Error::ConnectionError("transient login failure".into())
    }
    fn permanent() -> Error {
        Error::UsageError("credential rejected".into())
    }
    fn token_cancelled() -> Error {
        Error::TokenAcquisitionCancelled
    }
    let cases: [(LoginStep, u32, Interrupt, &str); 6] = [
        (LoginStep::Fail(transient), 3, Interrupt::None, "retried"),
        (LoginStep::Fail(transient), 1, Interrupt::None, "exhausted"),
        (
            LoginStep::Fail(token_cancelled),
            3,
            Interrupt::None,
            "token cancelled",
        ),
        (
            LoginStep::Fail(permanent),
            3,
            Interrupt::None,
            "not transient",
        ),
        (LoginStep::Block, 3, Interrupt::Cancel, "command cancelled"),
        (LoginStep::Block, 3, Interrupt::Drop, "dropped"),
    ];
    for (step, retry_count, interrupt, case) in cases {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        registry.lock().await.set_session_recovery(true);
        let logins = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let blocked = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut ctx = mars_context(addr);
        ctx.connect_retry_count = retry_count;
        ctx.connect_retry_interval = 0;
        ctx.tds_authentication_method = TdsAuthenticationMethod::ActiveDirectoryTokenCredential;
        ctx.auth_method_map.insert(
            TdsAuthenticationMethod::ActiveDirectoryTokenCredential,
            Box::new(ScriptedCredential {
                logins: logins.clone(),
                script: std::sync::Arc::new(vec![None, Some(step)]),
                blocked: blocked.clone(),
            }),
        );
        let mut client = connect_client(ctx, addr).await.expect("MARS connect");
        assert!(client.is_session_recovery_enabled(), "{case}");
        client.abort_mars_transport();
        assert!(client.mars_awaits_recovery(), "{case}");

        let handle = client.mars_handle().unwrap();
        let cancel = CancelHandle::new();
        let first: Option<Result<(), Error>> = match interrupt {
            Interrupt::None => Some(handle.acquire_session(true, None, None).await.map(drop)),
            Interrupt::Cancel => {
                let (result, ()) =
                    tokio::join!(handle.acquire_session(true, None, Some(&cancel)), async {
                        blocked.notified().await;
                        cancel.cancel();
                    });
                Some(result.map(drop))
            }
            Interrupt::Drop => {
                tokio::select! {
                    result = handle.acquire_session(true, None, None) => {
                        panic!("{case}: recovery finished: {:?}", result.map(drop));
                    }
                    () = blocked.notified() => None,
                }
            }
        };
        match (case, &first) {
            ("retried", Some(Ok(()))) => {}
            ("exhausted", Some(Err(Error::SessionRecoveryFailed { attempts: 1, .. })))
            | ("token cancelled", Some(Err(Error::TokenAcquisitionCancelled)))
            | ("not transient", Some(Err(Error::UsageError(_))))
            | ("command cancelled", Some(Err(Error::OperationCancelledError(_))))
            | ("dropped", None) => {
                assert!(client.mars_awaits_recovery(), "{case}");
                let mut lease = handle
                    .acquire_session(true, None, None)
                    .await
                    .unwrap_or_else(|error| panic!("{case}: {error:?}"));
                lease.execute("SELECT 1".to_string(), ()).await.unwrap();
                lease.close_query().await.unwrap();
            }
            (_, first) => panic!("{case}: unexpected first recovery {first:?}"),
        }
        assert!(!client.mars_awaits_recovery(), "{case}");
        assert_eq!(client.connection_recovery_count(), 1, "{case}");
        // The connection's own login, the scripted attempt, and the one that recovered.
        assert_eq!(
            logins.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "{case}"
        );
        let recovery_logins = {
            let store = store.lock().await;
            store
                .all()
                .keys()
                .filter(|&&id| {
                    store
                        .login_details(id)
                        .is_some_and(|login| login.recovery_login)
                })
                .count()
        };
        assert_eq!(recovery_logins, 2, "{case}");

        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
    }
}

/// Resetting a connection that broke while idle, or one that breaks with a
/// reset armed, keeps it: the recovery login is the reset. It asks to restore
/// the initial session state rather than the dead session's (MS-TDS 2.2.6.4: a
/// reset returns the session-state baseline to `InitSessionRecoveryData`), and
/// no request carries the reset bit after it. The reset still revokes the
/// handles of the borrower it recycles.
#[tokio::test]
async fn mock_mars_reset_of_a_broken_idle_connection_is_satisfied_by_recovery() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Reset {
        None,
        AfterBreak,
        BeforeBreak,
    }
    for reset in [Reset::None, Reset::AfterBreak, Reset::BeforeBreak] {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        {
            let mut reg = registry.lock().await;
            reg.set_session_recovery(true);
            reg.register("USE tempdb", int_rows_response("v", &[1]));
            reg.set_database_change("USE tempdb", "tempdb");
        }
        let mut ctx = mars_context(addr);
        ctx.connect_retry_count = 1;
        ctx.connect_retry_interval = 0;
        let mut client = connect_client(ctx, addr).await.expect("MARS connect");
        client.execute("USE tempdb".to_string(), ()).await.unwrap();
        client.close_query().await.unwrap();
        assert_eq!(client.current_database(), "tempdb", "{reset:?}");
        let mut stale = client.create_request().unwrap();

        if reset == Reset::BeforeBreak {
            client.try_prepare_reset_connection(false).unwrap();
            assert_eq!(client.database(), "master");
        }
        client.abort_mars_transport();
        assert!(client.mars_awaits_recovery(), "{reset:?}");
        if reset == Reset::AfterBreak {
            client.try_prepare_reset_connection(false).unwrap();
            assert!(client.mars_awaits_recovery(), "{reset:?}");
            assert_eq!(client.database(), "master");
        }
        if reset != Reset::None {
            let revoked = stale.execute("SELECT 1".to_string(), ()).await;
            assert!(matches!(revoked, Err(Error::UsageError(_))), "{revoked:?}");
            assert!(client.mars_awaits_recovery(), "{reset:?}");
        }

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        client.close_query().await.unwrap();
        assert!(!client.mars_awaits_recovery(), "{reset:?}");
        assert!(!client.reset_pending(), "{reset:?}");
        assert_eq!(client.connection_recovery_count(), 1, "{reset:?}");

        let (recovery_database, recovered_resets) = {
            let store = store.lock().await;
            let mut recovered = store.all().keys().filter(|&&id| {
                store
                    .login_details(id)
                    .is_some_and(|login| login.recovery_login)
            });
            let &id = recovered.next().expect("recovery login");
            assert!(recovered.next().is_none(), "{reset:?}");
            (
                store.login_details(id).unwrap().recovery_database.clone(),
                store.smp_details(id).unwrap().reset_connection_count,
            )
        };
        let expected = (reset == Reset::None).then(|| "tempdb".to_string());
        assert_eq!(recovery_database, expected, "{reset:?}");
        assert_eq!(recovered_resets, 0, "{reset:?}");

        drop(stale);
        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
    }
}

/// A primary that takes the armed reset for a request failing before anything
/// is sent hands the reset back to the connection, so a recovery that later
/// satisfies the reset leaves none reported pending.
#[tokio::test]
async fn mock_mars_primary_hands_back_a_reset_it_never_sent() {
    use mssql_tds::datatypes::sqltypes::SqlType;
    use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};

    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry.lock().await.set_session_recovery(true);
    let mut ctx = mars_context(addr);
    ctx.connect_retry_count = 1;
    ctx.connect_retry_interval = 0;
    let mut client = connect_client(ctx, addr).await.expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();

    // Past the one-byte name bound, so validation rejects it before any byte is written.
    let overlong_name = RpcParameter::new(
        Some(format!("@{}", "p".repeat(300))),
        StatusFlags::NONE,
        SqlType::Int(Some(1)),
    );
    let failed = client
        .execute_sp_executesql("SELECT 1".to_string(), vec![overlong_name], ())
        .await;
    assert!(matches!(failed, Err(Error::UsageError(_))), "{failed:?}");
    assert_eq!(client.active_mars_request_count(), 1, "admitted as carrier");
    client.close_query().await.unwrap();
    assert_eq!(client.active_mars_request_count(), 0);
    assert!(client.reset_pending());

    client.abort_mars_transport();
    assert!(client.mars_awaits_recovery());
    client.execute("SELECT 1".to_string(), ()).await.unwrap();
    client.close_query().await.unwrap();
    assert_eq!(client.connection_recovery_count(), 1);
    assert!(!client.reset_pending());

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_reset_connection_gates_sibling_until_ack() {
    let carrier_delay = Duration::from_millis(300);
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT CARRY",
            int_rows_response("v", &[100]).with_delay(carrier_delay),
        );
        reg.register("SELECT WAIT", int_rows_response("v", &[200]));
    }

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();
    assert!(client.reset_pending());

    let mut r1 = client.create_request().unwrap();
    let mut r2 = client.create_request().unwrap();

    // `join!` polls r1 first, so r1 claims the armed reset.
    let started = std::time::Instant::now();
    let (res1, res2) = tokio::join!(
        async {
            let r = r1.execute("SELECT CARRY".to_string(), ()).await?;
            assert_eq!(r, StatementResult::Rows);
            let v = expect_int(&r1.next_row().await?.unwrap());
            r1.close_query().await?;
            Ok::<i32, Error>(v)
        },
        async {
            let r = r2.execute("SELECT WAIT".to_string(), ()).await?;
            let waited = started.elapsed();
            assert_eq!(r, StatementResult::Rows);
            let v = expect_int(&r2.next_row().await?.unwrap());
            r2.close_query().await?;
            Ok::<(i32, Duration), Error>((v, waited))
        },
    );
    assert_eq!(res1.unwrap(), 100);
    let (value, waited) = res2.unwrap();
    assert_eq!(value, 200);
    // The sibling is admitted only after the carrier's acknowledgement, which
    // the mock holds back with the carrier's response.
    assert!(
        waited >= carrier_delay,
        "sibling ran before the reset was acknowledged ({waited:?})"
    );
    assert!(!client.reset_pending());

    // Exactly ONE of the two concurrent requests carried RESETCONNECTION, and
    // it was the first request on the wire.
    let smp = first_smp_details(&store).await;
    assert_eq!(smp.reset_connection_count, 1);
    assert_eq!(reset_bits(&smp), vec![0x08]);
    let batches: Vec<u8> = smp
        .tds_packets
        .iter()
        .filter(|packet| packet.packet_type == 0x01)
        .map(|packet| packet.status)
        .collect();
    assert_eq!(batches, vec![0x09, 0x01]);

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// The mock negotiates 4096-byte packets (README): 4088 payload bytes each.
const MOCK_PACKET_PAYLOAD: usize = 4096 - 8;

fn long_batch(chars: usize) -> String {
    let prefix = "SELECT 7 --";
    format!("{prefix}{}", "x".repeat(chars - prefix.len()))
}

/// `(status, length)` of the SQL batch packets the mock received on `sid`.
fn batch_packets(smp: &mssql_mock_tds::SmpConnectionDetails, sid: u16) -> Vec<(u8, u16)> {
    smp.tds_packets
        .iter()
        .filter(|packet| packet.sid == sid && packet.packet_type == 0x01)
        .map(|packet| (packet.status, packet.length))
        .collect()
}

#[tokio::test]
async fn mock_mars_multi_packet_request_waits_for_send_window() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    // Six packets: more than the initial window of four (MC-SMP 3.1.3.1).
    let sql = long_batch(5 * MOCK_PACKET_PAYLOAD / 2);
    registry
        .lock()
        .await
        .register(sql.clone(), int_rows_response("v", &[7]));

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let (mut request, result) =
        tokio::time::timeout(Duration::from_secs(10), client.execute_request(sql, ()))
            .await
            .expect("the window opens as the mock ACKs")
            .unwrap();
    assert_eq!(result, StatementResult::Rows);
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 7);
    request.close_query().await.unwrap();

    let smp = first_smp_details(&store).await;
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    let sid = smp.opened_sids[0];
    let statuses: Vec<u8> = batch_packets(&smp, sid).iter().map(|p| p.0).collect();
    assert_eq!(statuses, vec![0x00, 0x00, 0x00, 0x00, 0x00, 0x01]);

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_request_ending_on_packet_boundary_sends_empty_eom() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    // The ALL_HEADERS size is the client's choice; learn it from a probe.
    let probe = "SELECT 1";
    let (mut request, _) = client.execute_request(probe.to_string(), ()).await.unwrap();
    request.close_query().await.unwrap();
    let smp = first_smp_details(&store).await;
    let (_, probe_length) = *batch_packets(&smp, smp.opened_sids[0]).last().unwrap();
    let all_headers = usize::from(probe_length) - 8 - 2 * probe.len();

    // Five exactly full packets, then the EOM packet with no payload (issue #73).
    let sql = long_batch((5 * MOCK_PACKET_PAYLOAD - all_headers) / 2);
    assert_eq!((all_headers + 2 * sql.len()) % MOCK_PACKET_PAYLOAD, 0);
    registry
        .lock()
        .await
        .register(sql.clone(), int_rows_response("v", &[8]));
    let result = tokio::time::timeout(Duration::from_secs(10), request.execute(sql, ()))
        .await
        .expect("the mock answers only after the EOM packet")
        .unwrap();
    assert_eq!(result, StatementResult::Rows);
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 8);
    request.close_query().await.unwrap();

    let smp = first_smp_details(&store).await;
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    let packets = batch_packets(&smp, smp.opened_sids[0]);
    assert_eq!(
        packets[1..],
        [
            (0x00, 4096),
            (0x00, 4096),
            (0x00, 4096),
            (0x00, 4096),
            (0x00, 4096),
            (0x01, 8)
        ]
    );

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// No ACKs on the first session until `release` after its first DATA frame.
fn stalled_first_session(release: Duration) -> SmpMockConfig {
    SmpMockConfig {
        stall_ack_on_sid: Some(0),
        stall_ack_release_after: Some(release),
        ..Default::default()
    }
}

fn timeout_after(seconds: u32) -> ExecuteOptions<'static> {
    ExecuteOptions {
        timeout: Some(seconds),
        ..Default::default()
    }
}

#[tokio::test]
async fn mock_mars_request_timed_out_on_stalled_window_is_withdrawn() {
    // Only the initial window of four packets goes out before the request
    // times out waiting for credit. An `[MC-SMP]` frame is never torn, so the
    // request is withdrawn with EOM | IGNORE once credit returns, and its
    // session stays in use.
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(stalled_first_session(Duration::from_secs(2))).await;
    registry
        .lock()
        .await
        .register("SELECT 9", int_rows_response("v", &[9]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let mut request = client.create_request().unwrap();
    let started = std::time::Instant::now();
    let err = request
        .execute(long_batch(5 * MOCK_PACKET_PAYLOAD / 2), timeout_after(1))
        .await
        .expect_err("a stalled window must time out");
    assert!(matches!(err, Error::TimeoutError(_)), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(10));

    assert_eq!(
        request.execute("SELECT 9".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 9);
    request.close_query().await.unwrap();

    let smp = first_smp_details(&store).await;
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    assert_eq!(smp.opened_sids, vec![0]);
    let statuses: Vec<u8> = batch_packets(&smp, 0).iter().map(|p| p.0).collect();
    assert_eq!(statuses, vec![0x00, 0x00, 0x00, 0x00, 0x03, 0x01]);

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_withdrawn_reset_carrier_rearms_the_reset() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(stalled_first_session(Duration::from_secs(2))).await;
    registry
        .lock()
        .await
        .register("SELECT 9", int_rows_response("v", &[9]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();

    let mut carrier = client.create_request().unwrap();
    let err = carrier
        .execute(long_batch(5 * MOCK_PACKET_PAYLOAD / 2), timeout_after(1))
        .await
        .expect_err("a stalled window must time out");
    assert!(matches!(err, Error::TimeoutError(_)), "{err:?}");
    // The server discarded the ignored message with the reset bit in it.
    assert!(client.reset_pending());

    assert_eq!(
        carrier.execute("SELECT 9".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&carrier.next_row().await.unwrap().unwrap()), 9);
    carrier.close_query().await.unwrap();
    assert!(!client.reset_pending());

    let smp = first_smp_details(&store).await;
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    let statuses: Vec<u8> = batch_packets(&smp, 0).iter().map(|p| p.0).collect();
    assert_eq!(statuses, vec![0x08, 0x00, 0x00, 0x00, 0x03, 0x09]);

    drop(carrier);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A request dropped partway through sending its message: the server holds part
/// of it, so the session is not closed (that leaves the server session in the
/// kill state) and no ATTENTION may follow (MS-TDS 2.2.1.7). A packet with
/// IGNORE and EOM and no payload withdraws the message once send credit
/// returns. The reset bit it carried is handed back only after the server's
/// DONE_ERROR shows the message was discarded, so the next request carries the
/// reset on the same session.
#[tokio::test]
async fn mock_mars_request_dropped_mid_send_is_withdrawn() {
    // ACKs on the first session resume 2 s after its first frame: the
    // carrier's first four packets go out and its future is dropped waiting
    // for credit for the fifth.
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(stalled_first_session(Duration::from_secs(2))).await;
    registry
        .lock()
        .await
        .register("SELECT 9", int_rows_response("v", &[9]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();

    let mut carrier = client.create_request().unwrap();
    let interrupted = tokio::time::timeout(
        Duration::from_millis(500),
        carrier.execute(long_batch(5 * MOCK_PACKET_PAYLOAD / 2), ()),
    )
    .await;
    assert!(interrupted.is_err(), "the fifth packet has no credit");
    drop(carrier);
    assert!(!client.is_connection_dead());

    // Admitted only once the reset is handed back, after the DONE_ERROR: by
    // then the withdrawn session is cached again and carries the reset.
    let (mut fresh, res) = client
        .execute_request("SELECT 9".to_string(), ())
        .await
        .unwrap();
    assert_eq!(res, StatementResult::Rows);
    assert_eq!(expect_int(&fresh.next_row().await.unwrap().unwrap()), 9);
    fresh.close_query().await.unwrap();
    assert!(!client.reset_pending());
    assert_eq!(client.mars_unparsed_settlements().unwrap().withdrawals, 1);

    let smp = first_smp_details(&store).await;
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    assert!(smp.fin_sids.is_empty(), "{smp:?}");
    assert!(
        smp.tds_packets.iter().all(|p| p.packet_type != 0x06),
        "{smp:?}"
    );
    assert_eq!(smp.opened_sids, vec![0]);
    let packets = batch_packets(&smp, 0);
    let statuses: Vec<u8> = packets.iter().map(|p| p.0).collect();
    assert_eq!(statuses, vec![0x08, 0x00, 0x00, 0x00, 0x03, 0x09]);
    assert_eq!(packets[4].1, 8, "the withdrawal carries no payload");

    drop(fresh);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

#[tokio::test]
async fn mock_mars_request_blocked_before_its_first_packet_sends_nothing() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(stalled_first_session(Duration::from_secs(2))).await;
    // Four packets: the whole initial window (MC-SMP 3.1.3.1), none returned.
    let fill = long_batch(7 * MOCK_PACKET_PAYLOAD / 4);
    {
        let mut reg = registry.lock().await;
        reg.register(fill.clone(), int_rows_response("v", &[1]));
        reg.register("SELECT 9", int_rows_response("v", &[9]));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");

    let mut request = client.create_request().unwrap();
    assert_eq!(
        request.execute(fill, ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 1);
    request.close_query().await.unwrap();
    drop(request);

    client.try_prepare_reset_connection(false).unwrap();
    // The arm revokes earlier handles; this one carries the reset.
    let mut request = client.create_request().unwrap();
    let err = request
        .execute("SELECT 9".to_string(), timeout_after(1))
        .await
        .expect_err("no credit is left for the first packet");
    assert!(matches!(err, Error::TimeoutError(_)), "{err:?}");
    assert!(client.reset_pending());

    assert_eq!(
        request.execute("SELECT 9".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 9);
    request.close_query().await.unwrap();
    assert!(!client.reset_pending());

    let smp = first_smp_details(&store).await;
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    assert_eq!(smp.opened_sids, vec![0]);
    let statuses: Vec<u8> = batch_packets(&smp, 0).iter().map(|p| p.0).collect();
    assert_eq!(statuses, vec![0x00, 0x00, 0x00, 0x01, 0x09]);

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// 20,000 bytes in three uneven PLP chunks: the value spans several 4096-byte
/// TDS packets and its chunk headers fall at arbitrary packet offsets.
fn plp_bytes() -> Vec<u8> {
    (0..20_000u32).map(|i| (i % 251) as u8).collect()
}

fn plp_response() -> QueryResponse {
    let bytes = plp_bytes();
    let text: Vec<u16> = "plp text ".repeat(900).encode_utf16().collect();
    QueryResponse::new(
        vec![
            ColumnDefinition::new("b", SqlDataType::VarBinaryMax),
            ColumnDefinition::new("t", SqlDataType::NVarCharMax),
        ],
        vec![Row::new(vec![
            ColumnValue::VarBinaryMax(vec![
                bytes[..7_000].to_vec(),
                bytes[7_000..15_001].to_vec(),
                bytes[15_001..].to_vec(),
            ]),
            ColumnValue::NVarCharMax(vec![text[..4_001].to_vec(), text[4_001..].to_vec()]),
        ])],
    )
}

async fn read_all_rows(client: &mut TdsClient, sql: &str) -> Vec<Vec<ColumnValues>> {
    let result = client.execute(sql.to_string(), ()).await.unwrap();
    assert_eq!(result, StatementResult::Rows);
    let mut rows = Vec::new();
    while let Some(row) = client.next_row().await.unwrap() {
        rows.push(row);
    }
    client.close_query().await.unwrap();
    rows
}

#[tokio::test]
async fn mock_mars_reads_match_registered_data_across_frame_layouts() {
    let ints: Vec<i32> = (1..=400).collect();
    // Direct TDS, then SMP with one packet per frame, several packets per frame
    // (frames end mid-packet), and packets split across many frames.
    for (mars, split) in [
        (false, None),
        (true, None),
        (true, Some(10_000)),
        (true, Some(1_000)),
    ] {
        let cfg = SmpMockConfig {
            split_smp_data_chunk_size: split,
            ..Default::default()
        };
        let (addr, registry, store, shutdown_tx, server_handle) = start_mars_server(cfg).await;
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT INTS", int_rows_response("n", &ints));
            reg.register("SELECT PLP", plp_response());
        }
        let mut ctx = mars_context(addr);
        ctx.mars_enabled = mars;
        let mut client = connect_client(ctx, addr).await.expect("connect");
        assert_eq!(client.is_mars_enabled(), mars);

        let got: Vec<i32> = read_all_rows(&mut client, "SELECT INTS")
            .await
            .iter()
            .map(|row| expect_int(row))
            .collect();
        assert_eq!(got, ints, "mars={mars} split={split:?}");

        let rows = read_all_rows(&mut client, "SELECT PLP").await;
        assert_eq!(rows.len(), 1);
        match &rows[0][..] {
            [ColumnValues::Bytes(bytes), ColumnValues::String(text)] => {
                assert!(*bytes == plp_bytes(), "mars={mars} split={split:?}");
                assert_eq!(text.to_utf8_string(), "plp text ".repeat(900));
            }
            other => panic!("mars={mars} split={split:?}: {other:?}"),
        }

        if mars {
            let smp = first_smp_details(&store).await;
            assert!(smp.protocol_violations.is_empty(), "{smp:?}");
        }
        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
    }
}

#[tokio::test]
async fn mock_mars_requests_carry_shared_transaction_descriptor() {
    let (addr, _registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut request = client.create_request().unwrap();

    // MS-TDS 2.2.5.3.2: every request names the transaction it runs in.
    let descriptors = |smp: &mssql_mock_tds::SmpConnectionDetails| -> Vec<(u8, u64)> {
        smp.tds_packets
            .iter()
            .filter_map(|p| p.transaction_descriptor.map(|(d, _)| (p.packet_type, d)))
            .collect()
    };
    request.execute("SELECT 1".to_string(), ()).await.unwrap();
    request.close_query().await.unwrap();
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    request.execute("SELECT 1".to_string(), ()).await.unwrap();
    request.close_query().await.unwrap();
    request
        .execute_sp_executesql("SELECT 1".to_string(), Vec::new(), ())
        .await
        .unwrap();
    request.close_query().await.unwrap();
    client.commit_transaction_shared(None, ()).await.unwrap();
    request.execute("SELECT 1".to_string(), ()).await.unwrap();
    request.close_query().await.unwrap();

    let smp = first_smp_details(&store).await;
    let seen = descriptors(&smp);
    // Batch, BEGIN, batch, RPC, COMMIT, batch.
    let types: Vec<u8> = seen.iter().map(|(t, _)| *t).collect();
    assert_eq!(types, vec![0x01, 0x0E, 0x01, 0x03, 0x0E, 0x01]);
    let transaction = seen[2].1;
    assert_ne!(transaction, 0);
    assert_eq!(seen[0].1, 0, "autocommit before BEGIN");
    assert_eq!(seen[1].1, 0, "BEGIN runs outside a transaction");
    assert_eq!(seen[3].1, transaction, "RPC inside the transaction");
    assert_eq!(seen[4].1, transaction, "COMMIT names the transaction");
    assert_eq!(seen[5].1, 0, "autocommit after COMMIT");

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

struct BulkIntRow {
    value: i32,
    /// Notified when the row is reached, then waited on before writing it.
    gate: Option<(
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    )>,
}

#[async_trait::async_trait]
impl mssql_tds::connection::bulk_copy::BulkLoadRow for BulkIntRow {
    async fn write_to_packet(
        &self,
        writer: &mut mssql_tds::message::bulk_load::StreamingBulkLoadWriter<'_>,
        column_index: &mut usize,
    ) -> mssql_tds::core::TdsResult<()> {
        if let Some((reached, release)) = &self.gate {
            reached.notify_one();
            release.notified().await;
        }
        writer
            .write_column_value(*column_index, &ColumnValues::Int(self.value))
            .await?;
        *column_index += 1;
        Ok(())
    }
}

fn bulk_int_destination() -> Vec<mssql_tds::datatypes::bulk_copy_metadata::BulkCopyColumnMetadata> {
    use mssql_tds::datatypes::bulk_copy_metadata::{BulkCopyColumnMetadata, SqlDbType};
    vec![BulkCopyColumnMetadata::new(
        "id",
        SqlDbType::Int,
        SqlDbType::Int.to_tds_type(),
    )]
}

/// A transaction begun on one MARS session is shared by all, so a bulk copy's
/// internal transaction needs the connection to itself: with another request
/// active it is refused before anything is sent.
#[tokio::test]
async fn mock_mars_internal_bulk_transaction_requires_exclusive_use() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry
        .lock()
        .await
        .register("SELECT 1", int_rows_response("v", &[1, 2]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut open = client.create_request().unwrap();
    open.execute("SELECT 1".to_string(), ()).await.unwrap();
    let mut bulk = client.create_request().unwrap();

    let error = bulk
        .bulk_copy("dbo.t")
        .await
        .unwrap()
        .use_internal_transaction(true)
        .with_destination_metadata_for_test(bulk_int_destination())
        .write_to_server_zerocopy([BulkIntRow {
            value: 1,
            gate: None,
        }])
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::UsageError(message) if message.contains("exclusive use")),
        "{error:?}"
    );
    let smp = first_smp_details(&store).await;
    assert!(
        smp.tds_packets.iter().all(|p| p.packet_type != 0x0E),
        "no BEGIN was sent: {:?}",
        smp.tds_packets
    );

    open.close_query().await.unwrap();
    bulk.bulk_copy("dbo.t")
        .await
        .unwrap()
        .use_internal_transaction(true)
        .with_destination_metadata_for_test(bulk_int_destination())
        .write_to_server_zerocopy([BulkIntRow {
            value: 1,
            gate: None,
        }])
        .await
        .unwrap();

    let seen = stamped_descriptors(&first_smp_details(&store).await);
    let types: Vec<u8> = seen.iter().map(|(t, _)| *t).collect();
    assert_eq!(
        types,
        [0x01, 0x0E, 0x01, 0x0E],
        "SELECT, BEGIN, INSERT BULK, COMMIT"
    );
    assert_ne!(seen[2].1, 0, "INSERT BULK runs in the internal transaction");
    assert_eq!(seen[3].1, seen[2].1);

    drop((open, bulk));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Looks up the destination while another session begins a transaction.
struct BeginsTransactionDuringLookup;

#[async_trait::async_trait]
impl mssql_tds::test_client_support::MetadataRetriever for BeginsTransactionDuringLookup {
    async fn retrieve_metadata(
        &mut self,
        client: &mut mssql_tds::connection::tds_client::TdsClient,
        _table_name: &str,
        _timeout_sec: u32,
    ) -> mssql_tds::core::TdsResult<
        Vec<mssql_tds::datatypes::bulk_copy_metadata::BulkCopyColumnMetadata>,
    > {
        client
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
            .await?;
        Ok(bulk_int_destination())
    }
}

/// A transaction another session begins after the bulk copy's up-front check,
/// while it looks up the destination, still refuses the internal transaction
/// rather than sending a second BEGIN.
#[tokio::test]
async fn mock_mars_internal_bulk_transaction_rejects_a_transaction_begun_during_the_lookup() {
    let (addr, _registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut bulk = client.create_request().unwrap();
    let session = bulk.acquire_session_mut(true, None, None).await.unwrap();

    let error = mssql_tds::connection::bulk_copy::BulkCopy::with_retriever(
        session,
        "dbo.t",
        Box::new(BeginsTransactionDuringLookup),
    )
    .use_internal_transaction(true)
    .write_to_server_zerocopy([BulkIntRow {
        value: 1,
        gate: None,
    }])
    .await
    .unwrap_err();
    assert!(
        matches!(&error, Error::UsageError(message) if message.contains("active transaction")),
        "{error:?}"
    );

    let seen = stamped_descriptors(&first_smp_details(&store).await);
    let types: Vec<u8> = seen.iter().map(|(t, _)| *t).collect();
    assert_eq!(types, [0x0E], "only the other session's BEGIN was sent");

    // A claim left behind would refuse this with "internal transaction is open".
    tokio::time::timeout(
        Duration::from_secs(5),
        client.commit_transaction_shared(None, ()),
    )
    .await
    .expect("COMMIT did not settle")
    .expect("the refused bulk copy released its claim");

    drop(bulk);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// While a bulk copy's internal transaction is open, requests from other
/// sessions are refused rather than run inside a transaction the bulk copy
/// commits or rolls back on its own.
#[tokio::test]
async fn mock_mars_internal_bulk_transaction_refuses_other_sessions() {
    use std::sync::Arc;
    use tokio::sync::Notify;

    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry
        .lock()
        .await
        .register("SELECT 1", int_rows_response("v", &[1, 2]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let (reached, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let mut bulk = client.create_request().unwrap();
    let mut sibling = client.create_request().unwrap();

    let copy = async {
        bulk.bulk_copy("dbo.t")
            .await?
            .use_internal_transaction(true)
            .with_destination_metadata_for_test(bulk_int_destination())
            .write_to_server_zerocopy([BulkIntRow {
                value: 1,
                gate: Some((Arc::clone(&reached), Arc::clone(&release))),
            }])
            .await
    };
    let others = async {
        reached.notified().await;
        let statement = sibling.execute("SELECT 1".to_string(), ()).await;
        // Unrefused, the COMMIT would wait on the bulk copy's stamp, which the gate holds.
        let commit = tokio::time::timeout(
            Duration::from_secs(5),
            client.commit_transaction_shared(None, ()),
        )
        .await;
        release.notify_one();
        (statement, commit)
    };
    let (copied, (statement, commit)) = tokio::join!(copy, others);
    copied.unwrap();
    assert!(
        matches!(&statement, Err(Error::UsageError(message))
            if message.contains("internal transaction is open")),
        "{statement:?}"
    );
    assert!(
        matches!(&commit, Ok(Err(Error::UsageError(message)))
            if message.contains("internal transaction is open")),
        "COMMIT: {commit:?}"
    );

    sibling.execute("SELECT 1".to_string(), ()).await.unwrap();
    sibling.close_query().await.unwrap();
    let seen = stamped_descriptors(&first_smp_details(&store).await);
    let types: Vec<u8> = seen.iter().map(|(t, _)| *t).collect();
    assert_eq!(
        types,
        [0x0E, 0x01, 0x0E, 0x01],
        "BEGIN, INSERT BULK, COMMIT, then the sibling's SELECT"
    );
    assert_eq!(seen[3].1, 0, "the sibling ran after the commit");

    drop((bulk, sibling));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// `(packet type, transaction descriptor)` of every request's `ALL_HEADERS`, in order.
fn stamped_descriptors(smp: &mssql_mock_tds::SmpConnectionDetails) -> Vec<(u8, u64)> {
    smp.tds_packets
        .iter()
        .filter_map(|p| p.transaction_descriptor.map(|(d, _)| (p.packet_type, d)))
        .collect()
}

/// A leased session client outlives transaction changes made on other
/// sessions, so each request family stamps the transaction current when it is
/// sent (`MS-TDS 2.2.5.3.2`), not the one the client was created with.
#[tokio::test]
async fn mock_mars_leased_requests_carry_the_current_transaction() {
    use mssql_tds::connection::cursor_ops::CursorClient;
    use mssql_tds::connection::tds_client::StreamedParamStatus;
    use mssql_tds::message::parameters::rpc_parameters::{
        RpcParameter, StatusFlags, StreamedSqlType,
    };

    let (addr, _registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let handle = client.mars_handle().unwrap();
    let mut leases = Vec::new();
    for _ in 0..7 {
        leases.push(handle.acquire_session(false, None, None).await.unwrap());
    }
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    // The mock answers several of these with a bare DONE; only what was sent matters.
    let within = Duration::from_secs(5);

    let mut batch = leases.pop().unwrap();
    batch.execute("SELECT 1".to_string(), ()).await.unwrap();
    batch.close_query().await.unwrap();

    let mut unprepare = leases.pop().unwrap();
    let id = unprepare.register_prepared_handle_for_test(7);
    unprepare.unprepare(id, ()).await.unwrap();

    let mut prepared_batch = leases.pop().unwrap();
    let id = prepared_batch.register_prepared_handle_for_test(8);
    let rows = [Ok((0, Vec::new()))];
    let _ = tokio::time::timeout(
        within,
        prepared_batch.execute_sp_execute_batch_for_test(id, rows),
    )
    .await
    .expect("sp_execute batch did not settle");

    let mut streamed = leases.pop().unwrap();
    let value = RpcParameter::data_at_exec(
        Some("@v".to_string()),
        StatusFlags::NONE,
        StreamedSqlType::VarBinaryMax,
    );
    let status = streamed
        .begin_sp_executesql("SELECT @v".to_string(), vec![value], ())
        .await
        .unwrap();
    assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
    streamed.write_streamed_chunk(&[1, 2, 3]).await.unwrap();
    let _ = tokio::time::timeout(within, streamed.end_streamed_param())
        .await
        .expect("streamed sp_executesql did not settle");

    let mut cursor = leases.pop().unwrap();
    cursor.cursor_close(-1, None, None).await.unwrap();

    let mut dtc = leases.pop().unwrap();
    let _ = tokio::time::timeout(within, dtc.get_dtc_address())
        .await
        .expect("GetDtcAddress did not settle");

    let mut save = leases.pop().unwrap();
    save.save_transaction("sp1".to_string()).await.unwrap();

    let seen = stamped_descriptors(&first_smp_details(&store).await);
    let types: Vec<u8> = seen.iter().map(|(t, _)| *t).collect();
    // BEGIN, batch, sp_unprepare, sp_execute batch, streamed RPC, sp_cursorclose,
    // GetDtcAddress and SAVE.
    assert_eq!(types, [0x0E, 0x01, 0x03, 0x03, 0x03, 0x03, 0x0E, 0x0E]);
    assert_eq!(seen[0].1, 0, "BEGIN runs outside a transaction");
    let transaction = seen[1].1;
    assert_ne!(transaction, 0);
    let stale: Vec<usize> = (1..seen.len())
        .filter(|&index| seen[index].1 != transaction)
        .collect();
    assert!(stale.is_empty(), "stale descriptors on requests {stale:?}");

    drop((
        batch,
        unprepare,
        prepared_batch,
        streamed,
        cursor,
        dtc,
        save,
    ));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A streamed request keeps its transaction stamp until its end-of-message is
/// sent, so a transaction manager request on another session cannot end the
/// transaction it names while it is parked between chunks.
#[tokio::test]
async fn mock_mars_commit_waits_for_a_parked_streamed_request() {
    use mssql_tds::connection::tds_client::StreamedParamStatus;
    use mssql_tds::message::parameters::rpc_parameters::{
        RpcParameter, StatusFlags, StreamedSqlType,
    };

    let (addr, _registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    let mut request = client.create_request().unwrap();
    let value = RpcParameter::data_at_exec(
        Some("@v".to_string()),
        StatusFlags::NONE,
        StreamedSqlType::VarBinaryMax,
    );
    let status = request
        .begin_sp_executesql("SELECT @v".to_string(), vec![value], ())
        .await
        .unwrap();
    assert!(matches!(status, StreamedParamStatus::NeedData { .. }));

    {
        let commit = client.commit_transaction_shared(None, ());
        tokio::pin!(commit);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut commit)
                .await
                .is_err(),
            "COMMIT must wait for the parked request's end-of-message"
        );
        request.write_streamed_chunk(&[1, 2, 3]).await.unwrap();
        request.end_streamed_param().await.unwrap();
        commit.await.unwrap();
    }

    let smp = first_smp_details(&store).await;
    let seen = stamped_descriptors(&smp);
    let types: Vec<u8> = seen.iter().map(|(t, _)| *t).collect();
    assert_eq!(types, [0x0E, 0x03, 0x0E], "BEGIN, streamed RPC, COMMIT");
    assert_ne!(seen[1].1, 0);
    assert_eq!(seen[2].1, seen[1].1, "COMMIT names the RPC's transaction");
    let rpc_eom = smp
        .tds_packets
        .iter()
        .position(|p| p.packet_type == 0x03 && p.status & 0x01 != 0)
        .expect("RPC end-of-message");
    let commit_at = smp
        .tds_packets
        .iter()
        .rposition(|p| p.packet_type == 0x0E)
        .unwrap();
    assert!(rpc_eom < commit_at, "{:?}", smp.tds_packets);

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A bulk copy in the connection's transaction keeps it stamped until its rows'
/// end-of-message is sent, so a COMMIT from another session cannot end the
/// transaction between INSERT BULK and the rows it announced.
#[tokio::test]
async fn mock_mars_commit_waits_for_a_bulk_copy_to_send_its_rows() {
    use std::sync::Arc;
    use tokio::sync::Notify;

    let (addr, _registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    let (reached, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let mut bulk = client.create_request().unwrap();

    let copy = async {
        bulk.bulk_copy("dbo.t")
            .await?
            .with_destination_metadata_for_test(bulk_int_destination())
            .write_to_server_zerocopy([BulkIntRow {
                value: 1,
                gate: Some((Arc::clone(&reached), Arc::clone(&release))),
            }])
            .await
    };
    let commit = async {
        reached.notified().await;
        let commit = client.commit_transaction_shared(None, ());
        tokio::pin!(commit);
        let early = tokio::time::timeout(Duration::from_millis(200), &mut commit)
            .await
            .is_ok();
        release.notify_one();
        (early, commit.await)
    };
    let (copied, (early, committed)) = tokio::join!(copy, commit);
    copied.unwrap();
    assert!(!early, "COMMIT must wait for the bulk copy's rows");
    committed.unwrap();

    let smp = first_smp_details(&store).await;
    let seen = stamped_descriptors(&smp);
    let types: Vec<u8> = seen.iter().map(|(t, _)| *t).collect();
    assert_eq!(types, [0x0E, 0x01, 0x0E], "BEGIN, INSERT BULK, COMMIT");
    assert_ne!(seen[1].1, 0);
    assert_eq!(
        seen[2].1, seen[1].1,
        "COMMIT names the bulk copy's transaction"
    );
    let rows_eom = smp
        .tds_packets
        .iter()
        .position(|p| p.packet_type == 0x07 && p.status & 0x01 != 0)
        .expect("bulk load end-of-message");
    let commit_at = smp
        .tds_packets
        .iter()
        .rposition(|p| p.packet_type == 0x0E)
        .unwrap();
    assert!(rows_eom < commit_at, "{:?}", smp.tds_packets);

    drop(bulk);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A bulk copy whose timeout started early stamps its batch within that
/// operation's deadline: its wait behind another session's transaction request
/// ends there, not after a fresh per-batch budget.
#[tokio::test]
async fn mock_mars_bulk_copy_waits_for_a_transaction_request_only_until_its_deadline() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry.lock().await.register(
        mssql_mock_tds::TM_BEGIN_DELAY_KEY,
        QueryResponse::select_one().with_delay(Duration::from_secs(2)),
    );
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut bulk = client.create_request().unwrap();

    let begin = client.begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ());
    let copy = async {
        // The BEGIN holds the transaction lock until its delayed response.
        wait_for_smp_details(&store, |smp| {
            smp.tds_packets.iter().any(|p| p.packet_type == 0x0E)
        })
        .await;
        let mut copy = bulk
            .bulk_copy("dbo.t")
            .await?
            .timeout(Duration::from_secs(2))
            .with_destination_metadata_for_test(bulk_int_destination());
        // 1.2 s of the 2 s timeout are spent, so its deadline is 0.8 s away.
        copy.start_timeout_at(std::time::Instant::now() - Duration::from_millis(1200));
        let started = std::time::Instant::now();
        let copied = copy
            .write_to_server_zerocopy([BulkIntRow {
                value: 1,
                gate: None,
            }])
            .await;
        Ok::<_, Error>((copied, started.elapsed()))
    };
    let (begun, copied) = tokio::join!(begin, copy);
    begun.unwrap();
    let (copied, elapsed) = copied.unwrap();
    assert!(
        matches!(
            &copied,
            Err(Error::TimeoutError(mssql_tds::error::TimeoutErrorType::String(message)))
                if message.contains("waiting for a MARS transaction request")
        ),
        "{copied:?}"
    );
    assert!(
        (Duration::from_millis(700)..Duration::from_millis(1400)).contains(&elapsed),
        "{elapsed:?}"
    );
    let smp = first_smp_details(&store).await;
    let sent: Vec<u8> = smp.tds_packets.iter().map(|p| p.packet_type).collect();
    assert_eq!(sent, [0x0E], "only the BEGIN; no INSERT BULK or rows");

    drop(bulk);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

fn int_param(
    name: &str,
    value: i32,
) -> Vec<mssql_tds::message::parameters::rpc_parameters::RpcParameter> {
    use mssql_tds::datatypes::sqltypes::SqlType;
    use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};
    vec![RpcParameter::new(
        Some(name.to_string()),
        StatusFlags::NONE,
        SqlType::Int(Some(value)),
    )]
}

/// Prepared handles belong to the connection (MS-TDS 2.2.6.6), so a statement
/// prepared on one MARS session runs and is freed on another through its
/// handle, without being prepared again.
#[tokio::test]
async fn mock_mars_sessions_share_prepared_statement_handles() {
    use mssql_mock_tds::{RpcProcCall, SP_EXECUTE, SP_PREPEXEC, SP_UNPREPARE};
    use mssql_tds::connection::tds_client::PreparedStatement;

    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut registry = registry.lock().await;
        registry.register("SELECT @A + 1", int_rows_response("a", &[11]));
        registry.register("SELECT @B * 2", int_rows_response("b", &[42]));
        registry.register("SELECT 1", int_rows_response("v", &[1]));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut r1 = client.create_request().unwrap();
    let mut r2 = client.create_request().unwrap();
    let mut r3 = client.create_request().unwrap();
    let mut a = PreparedStatement::new("SELECT @A + 1");
    let mut b = PreparedStatement::new("SELECT @B * 2");
    let (mut orphan_a, mut orphan_b) = (None, None);

    // Prepared while both are open, so on two sessions.
    r1.execute_prepared(&mut a, int_param("@A", 10), &mut orphan_a, ())
        .await
        .unwrap();
    r2.execute_prepared(&mut b, int_param("@B", 21), &mut orphan_b, ())
        .await
        .unwrap();
    assert_eq!(expect_int(&r1.next_row().await.unwrap().unwrap()), 11);
    assert_eq!(expect_int(&r2.next_row().await.unwrap().unwrap()), 42);
    r1.close_query().await.unwrap();
    r2.close_query().await.unwrap();
    // Those two sessions are busy again, so r3 runs on a third.
    r1.execute("SELECT 1".to_string(), ()).await.unwrap();
    r2.execute("SELECT 1".to_string(), ()).await.unwrap();

    r3.execute_prepared(&mut a, int_param("@A", 1), &mut orphan_a, ())
        .await
        .unwrap();
    assert_eq!(expect_int(&r3.next_row().await.unwrap().unwrap()), 11);
    r3.close_query().await.unwrap();
    r3.execute_prepared(&mut b, int_param("@B", 3), &mut orphan_b, ())
        .await
        .unwrap();
    assert_eq!(expect_int(&r3.next_row().await.unwrap().unwrap()), 42);
    r3.close_query().await.unwrap();
    r3.unprepare(a.take_id().unwrap(), ()).await.unwrap();

    let smp = wait_for_smp_details(&store, |smp| smp.rpc_calls.len() >= 5).await;
    let call = |proc_id, first_int| RpcProcCall { proc_id, first_int };
    let (sids, calls): (Vec<u16>, Vec<RpcProcCall>) = smp.rpc_calls.iter().copied().unzip();
    assert_eq!(
        calls,
        [
            call(SP_PREPEXEC, None),
            call(SP_PREPEXEC, None),
            call(SP_EXECUTE, Some(1)),
            call(SP_EXECUTE, Some(2)),
            call(SP_UNPREPARE, Some(1)),
        ]
    );
    assert_ne!(sids[0], sids[1], "prepared on two sessions");
    assert!(
        sids[2..].iter().all(|sid| !sids[..2].contains(sid)),
        "run and freed on a session that prepared neither: {sids:?}"
    );

    r1.close_query().await.unwrap();
    r2.close_query().await.unwrap();
    drop((r1, r2, r3));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Without MARS the mock runs a prepared statement by its handle too: the
/// second execution reuses the handle the first one's `@handle` returned.
#[tokio::test]
async fn mock_prepared_statement_runs_by_its_handle_without_mars() {
    use mssql_tds::connection::tds_client::PreparedStatement;

    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry
        .lock()
        .await
        .register("SELECT @A + 1", int_rows_response("a", &[11]));
    let mut context = mars_context(addr);
    context.mars_enabled = false;
    let mut client = connect_client(context, addr).await.expect("connect");
    let mut statement = PreparedStatement::new("SELECT @A + 1");
    let mut orphan = None;

    for value in [10, 1] {
        client
            .execute_prepared(&mut statement, int_param("@A", value), &mut orphan, ())
            .await
            .unwrap();
        assert_eq!(expect_int(&client.next_row().await.unwrap().unwrap()), 11);
        client.close_query().await.unwrap();
        let id = statement.id().unwrap();
        assert_eq!(client.prepared_handle_for_test(id), Some(1), "run {value}");
    }
    client
        .unprepare(statement.take_id().unwrap(), ())
        .await
        .unwrap();

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// Responses whose final DONE arrives in a packet without EOM, the server
/// holding the payload-free packet that ends each message for `tail`: a request
/// that read its DONE is still pending server-side until that packet is sent.
fn delayed_tail(tail: Duration) -> SmpMockConfig {
    SmpMockConfig {
        empty_eom_after_response: true,
        empty_eom_delay: Some(tail),
        ..Default::default()
    }
}

/// Types of the transaction manager requests the server received while a
/// request on another session was still pending.
async fn tm_requests_beside_pending(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) -> Vec<u16> {
    first_smp_details(store).await.tm_requests_beside_pending
}

#[derive(Clone, Copy, Debug)]
enum TransactionOp {
    Begin,
    Commit,
    Rollback,
    Save,
}

async fn send_transaction_op(
    client: &TdsClient,
    op: TransactionOp,
) -> mssql_tds::core::TdsResult<()> {
    match op {
        TransactionOp::Begin => {
            client
                .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
        }
        TransactionOp::Commit => client.commit_transaction_shared(None, ()).await,
        TransactionOp::Rollback => client.rollback_transaction_shared(None, ()).await,
        TransactionOp::Save => client.save_transaction_shared("sp1".to_string()).await,
    }
}

/// A transaction manager request waits until a finished request's response is
/// complete server-side. SQL Server counts a request whose response's last
/// packet it still owes as pending, and refuses COMMIT and ROLLBACK then with
/// error 3981 (spec-ambiguities.md, MS-TDS 2.2.5.3.2). That holds whether the
/// request let its session go (closed) or kept it after reading to the end.
#[tokio::test]
async fn mock_mars_transaction_requests_wait_for_finished_responses() {
    use TransactionOp::*;
    for op in [Begin, Commit, Rollback, Save] {
        for closed in [true, false] {
            let (addr, registry, store, shutdown_tx, server_handle) =
                start_mars_server(delayed_tail(Duration::from_millis(200))).await;
            registry
                .lock()
                .await
                .register("SELECT 1", int_rows_response("v", &[1]));
            let mut client = connect_client(mars_context(addr), addr)
                .await
                .expect("MARS connect");
            if !matches!(op, Begin) {
                client
                    .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await
                    .unwrap();
            }
            let mut request = client.create_request().unwrap();
            request.execute("SELECT 1".to_string(), ()).await.unwrap();
            assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 1);
            assert!(request.next_row().await.unwrap().is_none());
            if closed {
                request.close_query().await.unwrap();
            }

            send_transaction_op(&client, op)
                .await
                .unwrap_or_else(|error| panic!("{op:?}, closed {closed}: {error:?}"));
            assert_eq!(
                tm_requests_beside_pending(&store).await,
                Vec::<u16>::new(),
                "{op:?}, closed {closed}"
            );

            drop(request);
            client.close_connection().await.unwrap();
            let _ = shutdown_tx.send(());
            let _ = server_handle.await;
        }
    }
}

/// The same holds for a transaction request a leased session client sends on
/// its own session (`MarsSessionLease`, as `mssql-odbc` statements use).
#[tokio::test]
async fn mock_mars_session_lease_commit_waits_for_a_siblings_finished_response() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(delayed_tail(Duration::from_millis(200))).await;
    registry
        .lock()
        .await
        .register("SELECT 1", int_rows_response("v", &[1]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let handle = client.mars_handle().unwrap();
    let mut lease = handle.acquire_session(false, None, None).await.unwrap();
    lease
        .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
        .await
        .unwrap();
    // The lease reads its BEGIN's last packet before its next message; let it
    // arrive, so only the sibling's response is still pending at the COMMIT.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut sibling = client.create_request().unwrap();
    sibling.execute("SELECT 1".to_string(), ()).await.unwrap();
    assert_eq!(expect_int(&sibling.next_row().await.unwrap().unwrap()), 1);
    assert!(sibling.next_row().await.unwrap().is_none());
    sibling.close_query().await.unwrap();

    lease.commit_transaction(None, None).await.unwrap();
    assert_eq!(tm_requests_beside_pending(&store).await, Vec::<u16>::new());

    lease.release();
    drop(sibling);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A leased session's own transaction request reads the packet that ends its
/// response before it returns: the lease keeps the session, so nothing else
/// would, and another transaction request sent meanwhile would find it pending.
#[tokio::test]
async fn mock_mars_session_lease_transaction_request_reads_its_response_end() {
    let (addr, _registry, store, shutdown_tx, server_handle) =
        start_mars_server(delayed_tail(Duration::from_millis(200))).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let handle = client.mars_handle().unwrap();
    let mut lease = handle.acquire_session(false, None, None).await.unwrap();
    lease
        .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
        .await
        .unwrap();

    client.commit_transaction_shared(None, ()).await.unwrap();
    assert_eq!(tm_requests_beside_pending(&store).await, Vec::<u16>::new());

    lease.release();
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A leased session's transaction request whose final DONE arrives within
/// its timeout, but the packet ending its response only after, keeps its
/// outcome and the connection: that packet is read as a settlement reads it,
/// within its own budget, once the outcome is known.
#[tokio::test]
async fn mock_mars_session_lease_transaction_outcome_stands_when_its_response_ends_late() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(delayed_tail(Duration::from_millis(900))).await;
    registry.lock().await.register(
        mssql_mock_tds::TM_COMMIT_DELAY_KEY,
        QueryResponse::select_one().with_delay(Duration::from_millis(400)),
    );
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let handle = client.mars_handle().unwrap();
    let mut lease = handle.acquire_session(false, None, None).await.unwrap();
    lease
        .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
        .await
        .unwrap();

    let committed = lease
        .commit_transaction_with_options(
            None,
            None,
            ExecuteOptions {
                timeout: Some(1),
                ..Default::default()
            },
        )
        .await;
    assert!(committed.is_ok(), "{committed:?}");
    assert!(!client.has_active_transaction());
    assert!(!client.is_connection_dead());

    lease.release();
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A BEGIN that times out after its response began the transaction (its
/// ENVCHANGE came before the ATTENTION) reports that it began one; one that
/// times out before anything began does not. Under MARS a caller undoing its
/// failed BEGIN needs this, as another session may have begun the active
/// transaction meanwhile. On the primary's path and a leased session's.
#[tokio::test]
async fn mock_mars_begin_failing_after_it_began_a_transaction_reports_it() {
    for leased in [false, true] {
        for began in [false, true] {
            let (addr, registry, _store, shutdown_tx, server_handle) =
                start_mars_server(SmpMockConfig::default()).await;
            registry.lock().await.register(
                if began {
                    mssql_mock_tds::TM_BEGIN_COMPLETION_DELAY_KEY
                } else {
                    mssql_mock_tds::TM_BEGIN_DELAY_KEY
                },
                QueryResponse::select_one().with_delay(Duration::from_secs(3)),
            );
            let mut client = connect_client(mars_context(addr), addr)
                .await
                .expect("MARS connect");
            let options = ExecuteOptions {
                timeout: Some(1),
                ..Default::default()
            };
            let (result, reported) = if leased {
                let handle = client.mars_handle().unwrap();
                let mut lease = handle.acquire_session(false, None, None).await.unwrap();
                let result = lease
                    .begin_transaction_with_options(
                        TransactionIsolationLevel::ReadCommitted,
                        None,
                        options,
                    )
                    .await;
                let reported = lease.last_transaction_request_began();
                lease.release();
                (result, reported)
            } else {
                let result = client
                    .begin_transaction_with_options(
                        TransactionIsolationLevel::ReadCommitted,
                        None,
                        options,
                    )
                    .await;
                (result, client.last_transaction_request_began())
            };
            let case = format!("leased {leased}, began {began}");
            assert!(
                matches!(result, Err(Error::TimeoutError(_))),
                "{case}: {result:?}"
            );
            assert_eq!(reported, began, "{case}");
            assert_eq!(client.has_active_transaction(), began, "{case}");
            assert!(!client.is_connection_dead(), "{case}");

            let _ = client.close_connection().await;
            let _ = shutdown_tx.send(());
            let _ = server_handle.await;
        }
    }
}

/// A transaction call refused while a command runs reports that it began
/// nothing, not the transaction an earlier call began.
#[tokio::test]
async fn mock_mars_refused_transaction_call_reports_no_transaction_began() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry
        .lock()
        .await
        .register("SELECT 1", int_rows_response("v", &[1]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    assert!(
        client
            .begin_transaction_if_none(TransactionIsolationLevel::ReadCommitted, None, ())
            .await
            .unwrap()
    );
    assert!(client.last_transaction_request_began());

    client.execute("SELECT 1".to_string(), ()).await.unwrap();
    let refused = client
        .begin_transaction_if_none(TransactionIsolationLevel::ReadCommitted, None, ())
        .await;
    assert!(matches!(refused, Err(Error::UsageError(_))), "{refused:?}");
    assert!(!client.last_transaction_request_began());

    client.close_query().await.unwrap();
    client.rollback_transaction(None, None).await.unwrap();
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A BEGIN outside a transaction while a request the application still holds
/// has output pending fails with SQL Server's error 3988 and begins nothing,
/// as measured on SQL Server 2025 (spec-ambiguities.md, MS-TDS 2.2.5.3.2):
/// only requests the application let go of are waited for.
#[tokio::test]
async fn mock_mars_begin_beside_a_held_pending_result_fails_with_3988() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let rows: Vec<i32> = (0..100_000).collect();
    registry
        .lock()
        .await
        .register("SELECT BIG", int_rows_response("n", &rows));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut held = client.create_request().unwrap();
    held.execute("SELECT BIG".to_string(), ()).await.unwrap();
    assert!(held.next_row().await.unwrap().is_some());

    let begin = client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await;
    match &begin {
        Err(Error::SqlServerError { diagnostics }) => assert_eq!(
            diagnostics
                .errors
                .iter()
                .map(|e| e.number)
                .collect::<Vec<_>>(),
            [3988]
        ),
        other => panic!("expected error 3988, got {other:?}"),
    }
    assert!(!client.has_active_transaction());
    assert!(!client.is_connection_dead());

    held.abandon_query(10).await.unwrap();
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    client.rollback_transaction_shared(None, ()).await.unwrap();
    drop(held);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A transaction manager response whose final DONE arrives before the packet
/// ending its message keeps its session: the tail is read and the session
/// cached, as for a request, instead of being closed with a `FIN`.
#[tokio::test]
async fn mock_mars_transaction_response_tail_keeps_its_session() {
    let (addr, _registry, store, shutdown_tx, server_handle) = start_mars_server(SmpMockConfig {
        empty_eom_after_response: true,
        ..Default::default()
    })
    .await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    client.commit_transaction_shared(None, ()).await.unwrap();
    client.wait_for_mars_idle(Some(5), None).await.unwrap();
    assert_eq!(client.mars_cached_session_count(), 1);

    let smp = first_smp_details(&store).await;
    assert_eq!(smp.opened_sids, vec![0], "{smp:?}");
    assert!(smp.fin_sids.is_empty(), "{smp:?}");
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A bulk copy's internal transaction needs the connection to itself, but a
/// sibling that finished its response only has its session settling: the claim
/// waits for that instead of refusing.
#[tokio::test]
async fn mock_mars_internal_bulk_transaction_waits_for_a_finished_siblings_tail() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(delayed_tail(Duration::from_millis(200))).await;
    registry
        .lock()
        .await
        .register("SELECT 1", int_rows_response("v", &[1]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut open = client.create_request().unwrap();
    open.execute("SELECT 1".to_string(), ()).await.unwrap();
    assert_eq!(expect_int(&open.next_row().await.unwrap().unwrap()), 1);
    assert!(open.next_row().await.unwrap().is_none());
    open.close_query().await.unwrap();

    let mut bulk = client.create_request().unwrap();
    bulk.bulk_copy("dbo.t")
        .await
        .unwrap()
        .use_internal_transaction(true)
        .with_destination_metadata_for_test(bulk_int_destination())
        .write_to_server_zerocopy([BulkIntRow {
            value: 1,
            gate: None,
        }])
        .await
        .unwrap();
    assert_eq!(tm_requests_beside_pending(&store).await, Vec::<u16>::new());

    drop((open, bulk));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A bulk copy on the primary client commits its internal transaction only once
/// its own bulk load's response is complete server-side, over two batches.
#[tokio::test]
async fn mock_mars_primary_internal_bulk_transaction_waits_for_its_own_tail() {
    let (addr, _registry, store, shutdown_tx, server_handle) =
        start_mars_server(delayed_tail(Duration::from_millis(200))).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    mssql_tds::connection::bulk_copy::BulkCopy::new(&mut client, "dbo.t")
        .use_internal_transaction(true)
        .batch_size(1)
        .with_destination_metadata_for_test(bulk_int_destination())
        .write_to_server_zerocopy([
            BulkIntRow {
                value: 1,
                gate: None,
            },
            BulkIntRow {
                value: 2,
                gate: None,
            },
        ])
        .await
        .unwrap();
    assert_eq!(tm_requests_beside_pending(&store).await, Vec::<u16>::new());

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// The wait for finished requests' responses counts against a transaction
/// request's own timeout: a wait and a response each within it, but not
/// together, time out, on the primary's path and on a leased session's.
#[tokio::test]
async fn mock_mars_transaction_request_timeout_covers_its_settlement_wait() {
    for leased in [false, true] {
        let tail = Duration::from_millis(1200);
        let (addr, registry, _store, shutdown_tx, server_handle) =
            start_mars_server(delayed_tail(tail)).await;
        {
            let mut registry = registry.lock().await;
            registry.register("SELECT 1", int_rows_response("v", &[1]));
            registry.register(
                mssql_mock_tds::TM_COMMIT_DELAY_KEY,
                QueryResponse::select_one().with_delay(tail),
            );
        }
        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        let handle = client.mars_handle().unwrap();
        let mut lease = if leased {
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            lease
                .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                .await
                .unwrap();
            Some(lease)
        } else {
            client
                .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .unwrap();
            None
        };
        // Lets the BEGIN's own response end first.
        tokio::time::sleep(tail + Duration::from_millis(200)).await;
        let mut sibling = client.create_request().unwrap();
        sibling.execute("SELECT 1".to_string(), ()).await.unwrap();
        assert!(sibling.next_row().await.unwrap().is_some());
        assert!(sibling.next_row().await.unwrap().is_none());
        sibling.close_query().await.unwrap();

        let options = ExecuteOptions {
            timeout: Some(2),
            ..Default::default()
        };
        let committed = match lease.as_mut() {
            Some(lease) => {
                lease
                    .commit_transaction_with_options(None, None, options)
                    .await
            }
            None => client.commit_transaction_shared(None, options).await,
        };
        // With the timeout restarting after the wait, the COMMIT would succeed.
        assert!(
            matches!(committed, Err(Error::TimeoutError(_))),
            "leased {leased}: {committed:?}"
        );

        if let Some(lease) = lease {
            drop(lease);
        }
        drop(sibling);
        let _ = client.close_connection().await;
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
    }
}
