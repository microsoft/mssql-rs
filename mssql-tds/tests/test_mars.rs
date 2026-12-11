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
    let smp = guard.smp_details(conn_id).expect("smp details").clone();
    assert!(
        smp.protocol_violations.is_empty(),
        "SMP protocol violations on connection {conn_id}: {:?}",
        smp.protocol_violations
    );
    smp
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
    let (addr, registry, store, shutdown_tx, server_handle) = start_mars_server(cfg).await;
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
    let _ = first_smp_details(&store).await;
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
    let (addr, registry, store, shutdown_tx, server_handle) =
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
    // Each command ran on the session the login opened: given back, it was
    // reused, not closed and opened again.
    let smp = first_smp_details(&store).await;
    assert_eq!(smp.opened_sids, vec![0], "{smp:?}");
    assert!(smp.fin_sids.is_empty(), "{smp:?}");

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    assert!(objections.is_empty(), "{objections:?}");
}

/// Reads every remaining result of the client's command.
async fn drain_results(client: &mut TdsClient) -> mssql_tds::core::TdsResult<()> {
    loop {
        while client.next_row().await?.is_some() {}
        if !client.advance_to_rows().await? {
            return Ok(());
        }
    }
}

/// Request messages of `packet_type` the mock received: packets carrying EOM
/// (`MS-TDS 2.2.3.1.2`).
async fn request_count(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    packet_type: u8,
) -> usize {
    first_smp_details(store)
        .await
        .tds_packets
        .iter()
        .filter(|p| p.packet_type == packet_type && p.status & 0x01 != 0)
        .count()
}

/// What the mock recorded against the client on every connection: each
/// protocol violation, and each `FIN` on a session whose request still ran.
async fn mock_objections(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) -> Vec<String> {
    let store = store.lock().await;
    store
        .all()
        .keys()
        .filter_map(|&id| store.smp_details(id))
        .flat_map(|smp| {
            smp.protocol_violations.iter().cloned().chain(
                smp.fins_on_active_requests
                    .iter()
                    .map(|sid| format!("FIN on session {sid} while its request ran")),
            )
        })
        .collect()
}

/// SQL batch and RPC request messages the mock received, on every connection.
async fn requests_received(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) -> usize {
    let store = store.lock().await;
    store
        .all()
        .keys()
        .filter_map(|&id| store.smp_details(id))
        .flat_map(|smp| &smp.tds_packets)
        .filter(|p| matches!(p.packet_type, 0x01 | 0x03) && p.status & 0x01 != 0)
        .count()
}

/// Waits until the mock has received more SQL batches and RPCs than `before`;
/// fails after 5 s.
async fn received_more_than(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    before: usize,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while requests_received(store).await <= before {
        assert!(
            std::time::Instant::now() < deadline,
            "no request reached the server"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A cancel handle that fires once the server has received the next SQL batch or
/// RPC, so a cancellation of a request the server delays answering lands while
/// the call waits for the response, however long its admission and send took.
async fn cancel_once_received(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) -> CancelHandle {
    let before = requests_received(store).await;
    let trigger = CancelHandle::new();
    let cancel = trigger.child_handle();
    let store = std::sync::Arc::clone(store);
    tokio::spawn(async move {
        received_more_than(&store, before).await;
        trigger.cancel();
    });
    cancel
}

/// Runs `call` until the server has received the next SQL batch or RPC, then
/// drops it, so a call whose response the server delays is dropped while the
/// server runs its request, however long its admission and send took. `None`
/// when it was dropped.
async fn drop_once_received<T>(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    call: impl std::future::Future<Output = T>,
) -> Option<T> {
    let before = requests_received(store).await;
    tokio::select! {
        output = call => Some(output),
        () = received_more_than(store, before) => None,
    }
}

/// Runs `call` until the mock's telemetry satisfies `ready`, then drops it;
/// `None` when it was dropped.
async fn drop_once<T>(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    ready: impl Fn(&mssql_mock_tds::SmpConnectionDetails) -> bool,
    call: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        output = call => Some(output),
        _ = wait_for_smp_details(store, ready) => None,
    }
}

/// Runs `call` until `active` requests are admitted on `client`'s connection,
/// then drops it; `None` when it was dropped. Fails after 5 s.
async fn drop_once_active<T>(
    client: &TdsClient,
    active: usize,
    call: impl std::future::Future<Output = T>,
) -> Option<T> {
    let admitted = async {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while client.active_mars_request_count() < active {
            assert!(
                std::time::Instant::now() < deadline,
                "the call was not admitted"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        output = call => Some(output),
        () = admitted => None,
    }
}

/// Every public way to write to a MARS primary's session, each driven as a
/// caller would: the `TdsClient`, `CursorClient` and primary `BulkCopy`
/// methods whose code reaches a transport write (a request, `ATTENTION` or
/// `EOM | IGNORE`, `MS-TDS 2.2.1.7`), and the calls that end a response by
/// writing. Methods that only continue a row's command, or call a row's code
/// with other arguments, are covered by that row (`docs/mars-test-plan.md`,
/// *MARS primary admission*).
#[derive(Debug, Clone, Copy)]
enum SendEntryPoint {
    Execute,
    InitializeSession,
    SpExecuteSql,
    StreamedSpExecuteSql,
    CancelUnsentStreamedWrite,
    CancelSentStreamedWrite,
    StoredProcedure,
    StoredProcedureOnConnection,
    Prepared,
    StreamedPrepared,
    PreparedBatch,
    StreamedPreparedBatch,
    DtcAddress,
    Transaction,
    Savepoint,
    SharedTransaction,
    SharedSavepoint,
    Attention,
    AttentionMidResponse,
    CloseQuery,
    CancelQuery,
    AbandonQuery,
    CursorOpen,
    CursorOpenWithParams,
    CursorFetch,
    CursorPositioned,
    CursorOption,
    CursorClose,
    CursorPrepExec,
    CursorPrepare,
    CursorExecute,
    CursorUnprepare,
    BulkCopy,
    BulkCopyInternalTransaction,
    TestUtilPrepare,
    TestUtilPrepared,
    TestUtilPreparedBatch,
}

impl SendEntryPoint {
    const ALL: [Self; 37] = [
        Self::Execute,
        Self::InitializeSession,
        Self::SpExecuteSql,
        Self::StreamedSpExecuteSql,
        Self::CancelUnsentStreamedWrite,
        Self::CancelSentStreamedWrite,
        Self::StoredProcedure,
        Self::StoredProcedureOnConnection,
        Self::Prepared,
        Self::StreamedPrepared,
        Self::PreparedBatch,
        Self::StreamedPreparedBatch,
        Self::DtcAddress,
        Self::Transaction,
        Self::Savepoint,
        Self::SharedTransaction,
        Self::SharedSavepoint,
        Self::Attention,
        Self::AttentionMidResponse,
        Self::CloseQuery,
        Self::CancelQuery,
        Self::AbandonQuery,
        Self::CursorOpen,
        Self::CursorOpenWithParams,
        Self::CursorFetch,
        Self::CursorPositioned,
        Self::CursorOption,
        Self::CursorClose,
        Self::CursorPrepExec,
        Self::CursorPrepare,
        Self::CursorExecute,
        Self::CursorUnprepare,
        Self::BulkCopy,
        Self::BulkCopyInternalTransaction,
        Self::TestUtilPrepare,
        Self::TestUtilPrepared,
        Self::TestUtilPreparedBatch,
    ];

    /// The packet type (`MS-TDS 2.2.3.1.1`) of the requests one call sends, and
    /// how many it sends.
    fn expected(self) -> (u8, usize) {
        match self {
            Self::Execute
            | Self::InitializeSession
            | Self::CloseQuery
            | Self::CancelQuery
            | Self::AbandonQuery => (0x01, 1),
            Self::SpExecuteSql
            | Self::StreamedSpExecuteSql
            | Self::CancelSentStreamedWrite
            | Self::StoredProcedure
            | Self::StoredProcedureOnConnection
            | Self::CursorOpen
            | Self::CursorOpenWithParams
            | Self::CursorFetch
            | Self::CursorPositioned
            | Self::CursorOption
            | Self::CursorClose
            | Self::CursorPrepExec
            | Self::CursorPrepare
            | Self::CursorExecute
            | Self::CursorUnprepare
            | Self::TestUtilPrepare => (0x03, 1),
            Self::CancelUnsentStreamedWrite => (0x03, 0),
            Self::StreamedPrepared => (0x03, 2),
            Self::Prepared
            | Self::PreparedBatch
            | Self::StreamedPreparedBatch
            | Self::TestUtilPrepared
            | Self::TestUtilPreparedBatch => (0x03, 3),
            Self::DtcAddress => (0x0E, 1),
            Self::Transaction | Self::SharedTransaction | Self::BulkCopyInternalTransaction => {
                (0x0E, 2)
            }
            Self::Savepoint | Self::SharedSavepoint => (0x0E, 3),
            Self::Attention => (0x06, 0),
            Self::AttentionMidResponse => (0x06, 1),
            Self::BulkCopy => (0x07, 1),
        }
    }

    async fn call(self, client: &mut TdsClient) -> mssql_tds::core::TdsResult<()> {
        use mssql_tds::connection::cursor_ops::CursorClient;
        use mssql_tds::connection::tds_client::{PreparedStatement, StreamedParamStatus};
        use mssql_tds::cursor::{
            CursorConcurrency, CursorOperation, CursorOptionCode, CursorOptionValue,
            CursorScrollOption, FetchDirection,
        };
        use mssql_tds::datatypes::sql_string::SqlString;
        use mssql_tds::datatypes::sqltypes::SqlType;
        use mssql_tds::message::parameters::rpc_parameters::{
            RpcParameter, StatusFlags, StreamedSqlType,
        };
        let streamed = || {
            RpcParameter::data_at_exec(
                Some("@v".to_string()),
                StatusFlags::NONE,
                StreamedSqlType::NVarcharMax,
            )
        };
        // The mock answers a cursor RPC with the registered query whose text it
        // carries, or a lone DONE, never with the procedure's OUTPUT values
        // (RETURNVALUE, `MS-TDS 2.2.7.19`), so the calls that return them fail
        // once their response was read to the end.
        fn without_outputs<T>(
            result: mssql_tds::core::TdsResult<T>,
        ) -> mssql_tds::core::TdsResult<()> {
            match result {
                Err(Error::ProtocolError(message)) if message.contains("Expected return value") => {
                    Ok(())
                }
                other => other.map(|_| ()),
            }
        }
        let (scroll, concurrency) = (
            CursorScrollOption::FORWARD_ONLY,
            CursorConcurrency::READONLY,
        );
        let mut statement = PreparedStatement::new("SELECT 1");
        let mut orphaned = None;
        match self {
            Self::Execute => {
                client.execute("SELECT 1".to_string(), ()).await?;
                drain_results(client).await?;
            }
            Self::InitializeSession => {
                client
                    .initialize_session(TransactionIsolationLevel::ReadCommitted, ())
                    .await?;
            }
            Self::SpExecuteSql => {
                client
                    .execute_sp_executesql("SELECT 1".to_string(), Vec::new(), ())
                    .await?;
                drain_results(client).await?;
            }
            Self::StreamedSpExecuteSql => {
                let status = client
                    .begin_sp_executesql(
                        "SELECT 1 WHERE @v IS NOT NULL".to_string(),
                        vec![streamed()],
                        (),
                    )
                    .await?;
                assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
                client.write_streamed_chunk(&[0x41, 0x00]).await?;
                let status = client.end_streamed_param().await?;
                assert!(matches!(status, StreamedParamStatus::Complete(_)));
                drain_results(client).await?;
            }
            Self::CancelUnsentStreamedWrite | Self::CancelSentStreamedWrite => {
                let status = client
                    .begin_sp_executesql(
                        "SELECT 1 WHERE @v IS NOT NULL".to_string(),
                        vec![streamed()],
                        (),
                    )
                    .await?;
                assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
                if matches!(self, Self::CancelSentStreamedWrite) {
                    // More than a packet, so part of the request is on the wire and
                    // the cancel withdraws it with EOM | IGNORE (`MS-TDS 2.2.1.7`).
                    client.write_streamed_chunk(&[0x41; 20_000]).await?;
                }
                client.cancel_streamed_write().await;
            }
            Self::StoredProcedure => {
                client
                    .execute_stored_procedure("dbo.p".to_string(), None, None, ())
                    .await?;
                drain_results(client).await?;
            }
            Self::StoredProcedureOnConnection => {
                let connection = client.client_connection_id();
                client
                    .execute_stored_procedure_on_connection(
                        "dbo.p".to_string(),
                        None,
                        None,
                        (),
                        connection,
                    )
                    .await?;
                drain_results(client).await?;
            }
            Self::Prepared => {
                for _ in 0..2 {
                    client
                        .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
                        .await?;
                    drain_results(client).await?;
                }
                let id = statement.take_id().unwrap();
                client.unprepare(id, ()).await?;
                // A released handle is skipped with no RPC.
                client.unprepare(id, ()).await?;
            }
            Self::StreamedPrepared => {
                let mut statement = PreparedStatement::new("SELECT 1 WHERE @v IS NOT NULL");
                let status = client
                    .begin_execute_prepared(&mut statement, vec![streamed()], &mut orphaned, ())
                    .await?;
                assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
                client.write_streamed_chunk(&[0x41, 0x00]).await?;
                let status = client
                    .end_execute_prepared_param(&mut statement, &mut orphaned)
                    .await?;
                assert!(matches!(status, StreamedParamStatus::Complete(_)));
                drain_results(client).await?;
                client.unprepare(statement.take_id().unwrap(), ()).await?;
            }
            Self::PreparedBatch => {
                client
                    .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
                    .await?;
                drain_results(client).await?;
                client
                    .execute_prepared_batch(
                        &mut statement,
                        vec![Ok((0, Vec::new()))],
                        &mut orphaned,
                        (),
                    )
                    .await?;
                client.unprepare(statement.take_id().unwrap(), ()).await?;
            }
            Self::StreamedPreparedBatch => {
                client
                    .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
                    .await?;
                drain_results(client).await?;
                client
                    .begin_execute_prepared_batch(
                        &mut statement,
                        vec![Ok((0, Vec::new()))],
                        &mut orphaned,
                        (),
                    )
                    .await?;
                drain_results(client).await?;
                client.unprepare(statement.take_id().unwrap(), ()).await?;
            }
            Self::DtcAddress => {
                client.get_dtc_address().await?;
                drain_results(client).await?;
            }
            Self::Transaction => {
                client
                    .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                    .await?;
                client.commit_transaction(None, None).await?;
            }
            Self::Savepoint => {
                assert!(
                    client
                        .begin_transaction_if_none(
                            TransactionIsolationLevel::ReadCommitted,
                            None,
                            ()
                        )
                        .await?
                );
                client.save_transaction("sp".to_string()).await?;
                client.rollback_transaction(None, None).await?;
            }
            Self::SharedTransaction => {
                client
                    .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await?;
                client.commit_transaction_shared(None, ()).await?;
            }
            Self::SharedSavepoint => {
                client
                    .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await?;
                client.save_transaction_shared("sp".to_string()).await?;
                client.rollback_transaction_shared(None, ()).await?;
            }
            Self::Attention => {
                assert!(
                    client
                        .send_attention_with_timeout(Duration::from_secs(2))
                        .await?
                );
            }
            Self::AttentionMidResponse => {
                client.execute("SELECT 1".to_string(), ()).await?;
                assert!(
                    client
                        .send_attention_with_timeout(Duration::from_secs(2))
                        .await?
                );
            }
            Self::CloseQuery => {
                client.execute("SELECT 1".to_string(), ()).await?;
                client.close_query().await?;
            }
            Self::CancelQuery => {
                client.execute("SELECT 1".to_string(), ()).await?;
                client.cancel_query(0).await?;
            }
            Self::AbandonQuery => {
                client.execute("SELECT 1".to_string(), ()).await?;
                client.abandon_query(0).await?;
            }
            Self::CursorOpen => without_outputs(
                client
                    .cursor_open("SELECT 2", scroll, concurrency, 0, None, None)
                    .await,
            )?,
            Self::CursorOpenWithParams => without_outputs(
                client
                    .cursor_open_with_params(
                        "SELECT 2 WHERE @v = 1",
                        vec![RpcParameter::new(
                            Some("@v".to_string()),
                            StatusFlags::NONE,
                            SqlType::Int(Some(1)),
                        )],
                        scroll,
                        concurrency,
                        0,
                        None,
                        None,
                    )
                    .await,
            )?,
            Self::CursorFetch => {
                client
                    .cursor_fetch(1, FetchDirection::NEXT, 0, 1, None, None)
                    .await?;
                drain_results(client).await?;
            }
            Self::CursorPositioned => {
                client
                    .perform_cursor_operation(
                        1,
                        CursorOperation::empty(),
                        1,
                        "",
                        Vec::new(),
                        None,
                        None,
                    )
                    .await?;
            }
            Self::CursorOption => {
                client
                    .set_cursor_option(
                        1,
                        CursorOptionCode::TextPtrOnly,
                        CursorOptionValue::Int(1),
                        None,
                        None,
                    )
                    .await?;
            }
            Self::CursorClose => client.cursor_close(1, None, None).await?,
            Self::CursorPrepExec => without_outputs(
                client
                    .cursor_prepexec("SELECT 2", Vec::new(), scroll, concurrency, 0, None, None)
                    .await,
            )?,
            Self::CursorPrepare => without_outputs(
                client
                    .cursor_prepare("SELECT 2", "", scroll, concurrency, None, None)
                    .await,
            )?,
            // `sp_cursorexecute` names no statement, so a value carries the one
            // the mock answers.
            Self::CursorExecute => without_outputs(
                client
                    .cursor_execute(
                        1,
                        vec![RpcParameter::new(
                            Some("@v".to_string()),
                            StatusFlags::NONE,
                            SqlType::NVarchar(
                                Some(SqlString::from_utf8_string("SELECT 2".to_string())),
                                8,
                            ),
                        )],
                        scroll,
                        concurrency,
                        0,
                        None,
                        None,
                    )
                    .await,
            )?,
            Self::CursorUnprepare => client.cursor_unprepare(1, None, None).await?,
            Self::BulkCopy | Self::BulkCopyInternalTransaction => {
                mssql_tds::connection::bulk_copy::BulkCopy::new(client, "dbo.t")
                    .use_internal_transaction(matches!(self, Self::BulkCopyInternalTransaction))
                    .with_destination_metadata_for_test(int_destination())
                    .write_to_server_zerocopy([GatedIntRow {
                        value: 1,
                        gate: None,
                    }])
                    .await?;
            }
            Self::TestUtilPrepare => {
                let prepared = client
                    .execute_sp_prepare_for_test("SELECT 2".to_string(), Vec::new(), ())
                    .await;
                // The mock returns no `@handle` for `sp_prepare`, so the call
                // fails once its response was read to the end.
                if !matches!(&prepared, Err(Error::ProtocolError(message))
                    if message.contains("output parameter"))
                {
                    prepared?;
                }
            }
            Self::TestUtilPrepared => {
                let (id, _) = client
                    .execute_sp_prepexec_for_test(
                        "SELECT 1".to_string(),
                        Vec::new(),
                        &mut orphaned,
                        (),
                    )
                    .await?;
                drain_results(client).await?;
                client
                    .execute_sp_execute_for_test(id, None, None, ())
                    .await?;
                drain_results(client).await?;
                client.execute_sp_unprepare_for_test(id, ()).await?;
            }
            Self::TestUtilPreparedBatch => {
                let (id, _) = client
                    .execute_sp_prepexec_for_test(
                        "SELECT 1".to_string(),
                        Vec::new(),
                        &mut orphaned,
                        (),
                    )
                    .await?;
                drain_results(client).await?;
                client
                    .execute_sp_execute_batch_for_test(id, vec![Ok((0, Vec::new()))])
                    .await?;
                client.execute_sp_unprepare_for_test(id, ()).await?;
            }
        }
        Ok(())
    }
}

/// A MARS primary holds a session only while a command runs, so every command
/// must be admitted before it sends, whichever entry point sends it: before
/// the connection's first command and after a command gave its session back,
/// each reaches the server, gives its session back where its response ends,
/// and leaves the connection usable and alive. The oracle is the mock's record
/// of the requests it received.
#[tokio::test]
async fn mock_mars_idle_primary_admits_every_send_entry_point() {
    let mut failures = Vec::new();
    for entry_point in SendEntryPoint::ALL {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        {
            let mut registry = registry.lock().await;
            registry.register("SELECT 1", int_rows_response("v", &[1]));
            registry.register(
                "SELECT 1 WHERE @v IS NOT NULL",
                int_rows_response("v", &[1]),
            );
            // A server cursor opens on its COLMETADATA (`MS-TDS 2.2.7.4`) without
            // rows, as `consume_cursor_open_response` reads it.
            registry.register("SELECT 2", int_rows_response("v", &[]));
            registry.register("SELECT 2 WHERE @v = 1", int_rows_response("v", &[]));
        }
        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        let (packet_type, per_call) = entry_point.expected();
        for when in ["first", "after a released session"] {
            if when != "first" {
                let used = async {
                    client.execute("SELECT 1".to_string(), ()).await?;
                    drain_results(&mut client).await
                }
                .await;
                if let Err(error) = used {
                    failures.push(format!("{entry_point:?}: the next command failed: {error}"));
                    break;
                }
            }
            let before = request_count(&store, packet_type).await;
            let Ok(outcome) =
                tokio::time::timeout(Duration::from_secs(10), entry_point.call(&mut client)).await
            else {
                failures.push(format!("{entry_point:?} {when}: did not return"));
                break;
            };
            let sent = request_count(&store, packet_type).await - before;
            let released = client.active_mars_request_count() == 0;
            let dead = client.is_connection_dead();
            let idle = client.wait_for_mars_idle(Some(5), None).await;
            let seen = (
                outcome.map_err(|e| e.to_string()),
                sent,
                released,
                dead,
                idle.map_err(|e| e.to_string()),
                client.active_mars_request_count(),
            );
            if seen != (Ok(()), per_call, true, false, Ok(()), 0) {
                failures.push(format!(
                    "{entry_point:?} {when}: (outcome, requests, released, dead, idle wait, \
                     active) = {seen:?}"
                ));
            }
        }
        let _ = client.close_connection().await;
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        if !objections.is_empty() {
            failures.push(format!(
                "{entry_point:?}: the server recorded {objections:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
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

/// The step, update count, DML counts and INFO messages a client reports after
/// each transaction request of one sequence, each sent after an UPDATE that
/// counted 3.
async fn results_after_transaction_requests(
    mars: bool,
) -> Vec<(&'static str, i64, Vec<i64>, Vec<String>)> {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.set_update_count("UPDATE T SET A = 1", 3);
        reg.register(
            mssql_mock_tds::TM_INFO_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_info_tokens(vec![
                mssql_mock_tds::InfoMessage::new(50001, 10, "from the transaction manager"),
            ]),
        );
    }
    let mut ctx = mars_context(addr);
    ctx.mars_enabled = mars;
    let mut client = connect_client(ctx, addr).await.expect("connect");
    assert_eq!(client.is_mars_enabled(), mars);
    let mut seen = Vec::new();
    for step in [
        "BEGIN",
        "SAVE",
        "BEGIN if none",
        "ROLLBACK",
        "BEGIN if none",
        "COMMIT",
    ] {
        client
            .execute("UPDATE T SET A = 1".to_string(), ())
            .await
            .unwrap();
        match step {
            "BEGIN" => client
                .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                .await
                .unwrap(),
            "SAVE" => client.save_transaction("sp".to_string()).await.unwrap(),
            "BEGIN if none" => {
                client
                    .begin_transaction_if_none(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await
                    .unwrap();
            }
            "ROLLBACK" => client.rollback_transaction(None, None).await.unwrap(),
            _ => client.commit_transaction(None, None).await.unwrap(),
        }
        let messages = client
            .info_messages()
            .iter()
            .map(|info| info.message.clone())
            .collect();
        seen.push((
            step,
            client.last_rows_affected(),
            client.take_dml_result_counts(),
            messages,
        ));
    }
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    seen
}

/// A transaction request is a new command of the client that sends it: the
/// last command's counts go and the response's INFO messages replace its
/// messages, unless it sent nothing (a BEGIN inside a transaction). A MARS
/// primary sends it on a session client of its own and must report what a
/// plain connection reports.
#[tokio::test]
async fn mock_mars_primary_transaction_request_starts_a_new_command() {
    let plain = results_after_transaction_requests(false).await;
    let info = || vec!["from the transaction manager".to_string()];
    assert_eq!(
        plain,
        [
            ("BEGIN", -1, vec![], info()),
            ("SAVE", -1, vec![], info()),
            ("BEGIN if none", 3, vec![3], vec![]),
            ("ROLLBACK", -1, vec![], info()),
            ("BEGIN if none", -1, vec![], info()),
            ("COMMIT", -1, vec![], info()),
        ]
    );
    assert_eq!(results_after_transaction_requests(true).await, plain);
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
                let smp = store.smp_details(id).unwrap();
                assert!(
                    smp.protocol_violations.is_empty(),
                    "major {major}: SMP protocol violations on connection {id}: {:?}",
                    smp.protocol_violations
                );
                let syns = smp.syn_windows.iter();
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

/// How the request carrying a connection reset ends: the reset's column of the
/// exit matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CarrierEnd {
    /// Its response is read to its end.
    Answered,
    /// The server answers it with an error, after the reset's acknowledgement.
    Failed,
    /// Part of it was on the wire when it was withdrawn with `EOM | IGNORE`, so
    /// the server ignored all of it, reset bit included (`MS-TDS 2.2.3.1.2`).
    Withdrawn,
    /// Cancelled with ATTENTION while the server holds its response back: the
    /// acknowledgement comes ahead of the attention's DONE, in the drain
    /// (`MS-TDS 2.2.1.7 / 3.2.5.9`, `docs/protocols/spec-ambiguities.md`).
    CancelledBeforeTheAcknowledgement,
    /// Ended the same way by its command timeout.
    TimedOutBeforeTheAcknowledgement,
    /// Cancelled with ATTENTION once its response, which opens with the reset's
    /// acknowledgement, began.
    CancelledAfterTheAcknowledgement,
    /// Dropped while the server runs it: its session is settled without reading
    /// the response, so the acknowledgement is never seen.
    DroppedAwaitingTheResponse,
}

impl CarrierEnd {
    const ALL: [Self; 7] = [
        Self::Answered,
        Self::Failed,
        Self::Withdrawn,
        Self::CancelledBeforeTheAcknowledgement,
        Self::TimedOutBeforeTheAcknowledgement,
        Self::CancelledAfterTheAcknowledgement,
        Self::DroppedAwaitingTheResponse,
    ];

    /// Whether the carrier's call failed the way this end does; `None` when it
    /// was dropped.
    fn ended_this_way(self, outcome: &Option<mssql_tds::core::TdsResult<()>>) -> bool {
        match (self, outcome) {
            (Self::Answered, Some(Ok(()))) => true,
            (Self::Failed, Some(Err(error))) => matches!(error, Error::SqlServerError { .. }),
            (Self::Withdrawn, Some(Err(error))) => matches!(
                error,
                Error::OperationCancelledError(_) | Error::UsageError(_)
            ),
            (
                Self::CancelledBeforeTheAcknowledgement | Self::CancelledAfterTheAcknowledgement,
                Some(Err(error)),
            ) => matches!(error, Error::OperationCancelledError(_)),
            (Self::TimedOutBeforeTheAcknowledgement, Some(Err(error))) => {
                matches!(error, Error::TimeoutError(_))
            }
            (Self::DroppedAwaitingTheResponse, None) => true,
            _ => false,
        }
    }
}

/// What carries a connection reset: the reset's row of the exit matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Carrier {
    Primary,
    Request,
    /// A session leased with `MarsHandle::acquire_session`.
    Lease,
}

/// The streamed statement a carrier withdraws.
const STREAMED_CARRIER: &str = "SELECT 1 WHERE @v IS NOT NULL";

fn streamed_value() -> mssql_tds::message::parameters::rpc_parameters::RpcParameter {
    use mssql_tds::message::parameters::rpc_parameters::{
        RpcParameter, StatusFlags, StreamedSqlType,
    };
    RpcParameter::data_at_exec(
        Some("@v".to_string()),
        StatusFlags::NONE,
        StreamedSqlType::NVarcharMax,
    )
}

/// A one-second command timeout, which expires while the server holds back the
/// response to `SELECT SLOW`.
fn timing_out() -> ExecuteOptions<'static> {
    ExecuteOptions {
        timeout: Some(1),
        ..Default::default()
    }
}

/// Ends a client's reset-carrying command, the primary's or a lease's, the way
/// `end` says, as a caller would; `None` when the call was dropped.
async fn end_client_carrier(
    end: CarrierEnd,
    client: &mut TdsClient,
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) -> Option<mssql_tds::core::TdsResult<()>> {
    use mssql_tds::connection::tds_client::StreamedParamStatus;
    let mut cancel = match end {
        CarrierEnd::CancelledBeforeTheAcknowledgement => cancel_once_received(store).await,
        _ => CancelHandle::new(),
    };
    // A configured budget is what lets a cancelled write withdraw the request.
    cancel.set_cancel_timeout_secs(5);
    let cancellable = ExecuteOptions {
        cancel: Some(&cancel),
        ..Default::default()
    };
    let call = async {
        match end {
            CarrierEnd::Answered => {
                client.execute("SELECT 9".to_string(), ()).await?;
                drain_results(client).await
            }
            CarrierEnd::Failed => client
                .execute("SELECT FAIL".to_string(), ())
                .await
                .map(drop),
            CarrierEnd::Withdrawn => {
                let status = client
                    .begin_sp_executesql(
                        STREAMED_CARRIER.to_string(),
                        vec![streamed_value()],
                        cancellable,
                    )
                    .await?;
                assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
                // More than a packet of the value is on the wire when the write is cancelled.
                client.write_streamed_chunk(&[0x41; 20_000]).await?;
                cancel.cancel();
                client.write_streamed_chunk(&[0x41, 0x00]).await
            }
            CarrierEnd::CancelledBeforeTheAcknowledgement => client
                .execute("SELECT SLOW".to_string(), cancellable)
                .await
                .map(drop),
            CarrierEnd::TimedOutBeforeTheAcknowledgement => client
                .execute("SELECT SLOW".to_string(), timing_out())
                .await
                .map(drop),
            CarrierEnd::CancelledAfterTheAcknowledgement => {
                client
                    .execute("SELECT BIG".to_string(), cancellable)
                    .await?;
                client.next_row().await?;
                cancel.cancel();
                while client.next_row().await?.is_some() {}
                Ok(())
            }
            CarrierEnd::DroppedAwaitingTheResponse => client
                .execute("SELECT SLOW".to_string(), ())
                .await
                .map(drop),
        }
    };
    if end == CarrierEnd::DroppedAwaitingTheResponse {
        drop_once_received(store, call).await
    } else {
        Some(call.await)
    }
}

/// [`end_client_carrier`] for a request's command.
async fn end_request_carrier(
    end: CarrierEnd,
    request: &mut mssql_tds::connection::mars::TdsRequest,
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) -> Option<mssql_tds::core::TdsResult<()>> {
    use mssql_tds::connection::tds_client::StreamedParamStatus;
    let mut cancel = match end {
        CarrierEnd::CancelledBeforeTheAcknowledgement => cancel_once_received(store).await,
        _ => CancelHandle::new(),
    };
    // A configured budget is what lets a cancelled write withdraw the request.
    cancel.set_cancel_timeout_secs(5);
    let cancellable = ExecuteOptions {
        cancel: Some(&cancel),
        ..Default::default()
    };
    let call = async {
        match end {
            CarrierEnd::Answered => {
                request.execute("SELECT 9".to_string(), ()).await?;
                drain_request(request).await
            }
            CarrierEnd::Failed => request
                .execute("SELECT FAIL".to_string(), ())
                .await
                .map(drop),
            CarrierEnd::Withdrawn => {
                let status = request
                    .begin_sp_executesql(
                        STREAMED_CARRIER.to_string(),
                        vec![streamed_value()],
                        cancellable,
                    )
                    .await?;
                assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
                // More than a packet of the value is on the wire when the write is cancelled.
                request.write_streamed_chunk(&[0x41; 20_000]).await?;
                cancel.cancel();
                request.write_streamed_chunk(&[0x41, 0x00]).await
            }
            CarrierEnd::CancelledBeforeTheAcknowledgement => request
                .execute("SELECT SLOW".to_string(), cancellable)
                .await
                .map(drop),
            CarrierEnd::TimedOutBeforeTheAcknowledgement => request
                .execute("SELECT SLOW".to_string(), timing_out())
                .await
                .map(drop),
            CarrierEnd::CancelledAfterTheAcknowledgement => {
                request
                    .execute("SELECT BIG".to_string(), cancellable)
                    .await?;
                request.next_row().await?;
                cancel.cancel();
                while request.next_row().await?.is_some() {}
                Ok(())
            }
            CarrierEnd::DroppedAwaitingTheResponse => request
                .execute("SELECT SLOW".to_string(), ())
                .await
                .map(drop),
        }
    };
    if end == CarrierEnd::DroppedAwaitingTheResponse {
        drop_once_received(store, call).await
    } else {
        Some(call.await)
    }
}

/// Arms a connection reset, ends the request that carries it the way `end`
/// says, on `carrier`, then sends the next request the same way; returns what
/// went wrong, if anything.
async fn reset_carrier_ending(end: CarrierEnd, carrier: Carrier) -> Option<String> {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let values: Vec<i32> = (0..100_000).collect();
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 9", int_rows_response("v", &[9]));
        reg.register(
            "SELECT FAIL",
            QueryResponse::error_only(mssql_mock_tds::TerminalError::new(
                50000,
                16,
                "failed on purpose",
            )),
        );
        // More than the 64-frame receive window, so the response is still
        // arriving when it is cancelled.
        reg.register("SELECT BIG", int_rows_response("v", &values));
        // Held back well past the one-second timeout of `timing_out`.
        reg.register(
            "SELECT SLOW",
            int_rows_response("v", &[1]).with_delay(Duration::from_secs(10)),
        );
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let handle = client.mars_handle().unwrap();
    client.try_prepare_reset_connection(false).unwrap();
    // Created once the reset is armed, which revokes the requests before it.
    let mut request = (carrier == Carrier::Request).then(|| client.create_request().unwrap());
    let ended = match carrier {
        Carrier::Primary => end_client_carrier(end, &mut client, &store).await,
        Carrier::Request => end_request_carrier(end, request.as_mut().unwrap(), &store).await,
        Carrier::Lease => {
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            let ended = end_client_carrier(end, &mut lease, &store).await;
            // A lease settles its reset as it gives its session back.
            lease.release();
            ended
        }
    };
    if end == CarrierEnd::DroppedAwaitingTheResponse {
        // A dropped request's session is settled in the background.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !client.is_connection_dead() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let pending = client.reset_pending();
    let next = async {
        let row = match carrier {
            Carrier::Primary => {
                client.execute("SELECT 9".to_string(), ()).await?;
                let row = client.next_row().await?;
                client.close_query().await?;
                row
            }
            Carrier::Request => {
                let request = request.as_mut().unwrap();
                request.execute("SELECT 9".to_string(), ()).await?;
                let row = request.next_row().await?;
                request.close_query().await?;
                row
            }
            Carrier::Lease => {
                let mut lease = handle.acquire_session(false, None, None).await?;
                lease.execute("SELECT 9".to_string(), ()).await?;
                let row = lease.next_row().await?;
                lease.close_query().await?;
                lease.release();
                row
            }
        };
        Ok::<_, Error>(row.map(|row| expect_int(&row)))
    }
    .await;
    drop(request);
    let seen = (
        end.ended_this_way(&ended),
        pending,
        match &next {
            Ok(Some(9)) => "answered",
            Err(Error::ConnectionClosed(_)) => "refused",
            _ => "other",
        },
        client.is_connection_dead(),
        client.reset_pending(),
    );
    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let bits = reset_bits(&first_smp_details(&store).await);
    let objections = mock_objections(&store).await;
    // The reset bit on the wire, request by request.
    let (expected, expected_bits) = match end {
        CarrierEnd::Withdrawn => ((true, true, "answered", false, false), vec![0x08, 0x08]),
        CarrierEnd::DroppedAwaitingTheResponse => {
            ((true, false, "refused", true, false), vec![0x08])
        }
        _ => ((true, false, "answered", false, false), vec![0x08]),
    };
    (seen != expected || bits != expected_bits || !objections.is_empty()).then(|| {
        format!(
            "{end:?} on the {carrier:?}: (ended this way, reset pending, next request, dead, \
             reset pending after it) = {seen:?} after {ended:?}; next: {next:?}; reset bits \
             {bits:?}; the server recorded {objections:?}"
        )
    })
}

/// A connection reset is settled however the request carrying it ends, on the
/// primary, on a request and on a leased session, and the next request shows
/// it. Read to its end, failing after its acknowledgement, or ended with
/// ATTENTION by a cancellation or its timeout, before its response began or
/// after, the reset is done: the next request carries no reset bit. SQL Server
/// acknowledges the reset of a request cancelled before its response ahead of
/// the attention's DONE (`MS-TDS 2.2.1.7 / 3.2.5.9`,
/// `docs/protocols/spec-ambiguities.md`), so the drain settles it. Withdrawn
/// with `EOM | IGNORE`, it was ignored with the rest of the message, so it is
/// armed again and the next request carries it (`MS-TDS 2.2.3.1.2`). Dropped
/// while the server runs it, its acknowledgement is never read, so the
/// connection is retired (`ResetCarrierGuard`) and the next request refused.
#[tokio::test]
async fn mock_mars_reset_is_settled_however_its_carrier_ends() {
    let rows = CarrierEnd::ALL.into_iter().flat_map(|end| {
        [Carrier::Primary, Carrier::Request, Carrier::Lease].map(|carrier| (end, carrier))
    });
    let failures: Vec<String> = futures::future::join_all(
        rows.map(|(end, carrier)| Box::pin(reset_carrier_ending(end, carrier))),
    )
    .await
    .into_iter()
    .flatten()
    .collect();
    assert!(failures.is_empty(), "{failures:#?}");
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
    let objections = mock_objections(&store).await;
    assert!(objections.is_empty(), "{objections:?}");
}

/// A request that ran outside any transaction and is dropped after a sibling
/// began one could not have changed that transaction, so the connection stays
/// usable: whether a dropped request retires the connection depends on the
/// transaction it ran in, not on the one the connection has now. Its response,
/// fully received, is drained locally, without ATTENTION.
#[tokio::test]
async fn mock_mars_autocommit_request_dropped_beside_a_sibling_transaction_keeps_the_connection() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT FIVE", int_rows_response("v", &[1, 2, 3, 4, 5]));
        reg.register("SELECT OK", int_rows_response("v", &[99]));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut leaky = client.create_request().unwrap();
    leaky.execute("SELECT FIVE".to_string(), ()).await.unwrap();
    assert_eq!(expect_int(&leaky.next_row().await.unwrap().unwrap()), 1);
    // Its response is fully sent, so the server takes a BEGIN beside it.
    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    drop(leaky);
    assert!(
        !client.is_connection_dead(),
        "the dropped request ran outside the transaction"
    );
    client.wait_for_mars_idle(Some(5), None).await.unwrap();
    let (mut fresh, _) = client
        .execute_request("SELECT OK".to_string(), ())
        .await
        .unwrap();
    assert_eq!(expect_int(&fresh.next_row().await.unwrap().unwrap()), 99);
    fresh.close_query().await.unwrap();
    drop(fresh);
    client.commit_transaction_shared(None, ()).await.unwrap();
    let smp = first_smp_details(&store).await;
    assert!(
        !smp.tds_packets.iter().any(|p| p.packet_type == 0x06),
        "drained locally: {smp:?}"
    );
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    assert!(objections.is_empty(), "{objections:?}");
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
    let objections = mock_objections(&store).await;
    assert!(objections.is_empty(), "{objections:?}");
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
    // The unacknowledged ATTENTION retired the connection at once
    // (`NetworkTransport::set_known_dead`), so the cleanup found its session
    // closed and invalidated the response it skipped.
    assert_eq!(
        client.mars_env_uncertain_and_recovery_disabled(),
        Some((true, true))
    );
    assert!(matches!(
        client.execute_request("SELECT OK".to_string(), ()).await,
        Err(Error::ConnectionClosed(_))
    ));
    let smp = first_smp_details(&store).await;
    assert!(smp.fin_sids.is_empty(), "{smp:?}");

    drop(client);
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    assert!(objections.is_empty(), "{objections:?}");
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
    let interrupted =
        drop_once_received(&store, request.execute("SELECT SLOW".to_string(), ())).await;
    assert!(interrupted.is_none(), "the response is delayed");
    assert!(matches!(
        request.next_row().await,
        Err(Error::UsageError(_))
    ));
    assert_eq!(client.active_mars_request_count(), 1, "still settling");
    assert_eq!(
        client.mars_env_uncertain_and_recovery_disabled(),
        Some((true, true))
    );
    assert!(!client.is_environment_known());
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
    assert!(client.is_environment_known());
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
        let interrupted =
            drop_once_received(&store, client.execute("SELECT SLOW".to_string(), ())).await;
        assert!(interrupted.is_none(), "the response is delayed");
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
            let interrupted =
                drop_once_received(&store, lease.execute("SELECT SLOW".to_string(), ())).await;
            assert!(interrupted.is_none(), "the response is delayed");
            lease.release();
            client.wait_for_mars_idle(Some(5), None).await.unwrap();
            assert_eq!(client.mars_unparsed_settlements().unwrap().attentions, 2);
            let (mut next, _) = client
                .execute_request("SELECT 9".to_string(), ())
                .await
                .unwrap();
            assert_eq!(expect_int(&next.next_row().await.unwrap().unwrap()), 9);
            next.close_query().await.unwrap();
            // Each settled session was cached and reused, not closed and opened again.
            let smp = first_smp_details(&store).await;
            assert_eq!(smp.opened_sids, vec![0], "{smp:?}");
            assert!(smp.fin_sids.is_empty(), "{smp:?}");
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

/// A primary call that continues a response: the dropped-mid-response column of
/// the exit matrix. [`ErrorExit`]'s rows drop a call only before its result set
/// opens; these drop one while it is open, or while a streamed parameter is
/// being sent. `complete_current_result` is the one continuing call missing: it
/// waits only on an RPC row set's control-token tail, which the mock sends with
/// the row set, and it takes the same guard as `advance`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ContinuingCall {
    NextRowInto,
    NextRowCursor,
    ReadRowColumn,
    ReadActivePlpChunk,
    FinishRowInto,
    FinishRowPrefixInto,
    PeekPastCurrentRow,
    NextRow,
    Advance,
    AdvanceToRows,
    CloseQuery,
    WriteStreamedChunk,
}

impl ContinuingCall {
    const ALL: [Self; 12] = [
        Self::NextRowInto,
        Self::NextRowCursor,
        Self::ReadRowColumn,
        Self::ReadActivePlpChunk,
        Self::FinishRowInto,
        Self::FinishRowPrefixInto,
        Self::PeekPastCurrentRow,
        Self::NextRow,
        Self::Advance,
        Self::AdvanceToRows,
        Self::CloseQuery,
        Self::WriteStreamedChunk,
    ];

    /// Opens [`wide_row_response`]'s result set, or a streamed parameter, and
    /// polls this call once, on the test's single thread, so the server cannot
    /// send meanwhile: the call must be waiting on it mid-response when it is
    /// dropped. Returns whether it was.
    async fn drop_mid_response(self, client: &mut TdsClient) -> mssql_tds::core::TdsResult<bool> {
        use futures::FutureExt;
        use mssql_tds::connection::tds_client::{CursorColumn, StreamedParamStatus};
        use mssql_tds::datatypes::row_writer::DefaultRowWriter;
        use mssql_tds::message::parameters::rpc_parameters::{
            RpcParameter, StatusFlags, StreamedSqlType,
        };
        if self == Self::WriteStreamedChunk {
            let streamed = RpcParameter::data_at_exec(
                Some("@v".to_string()),
                StatusFlags::NONE,
                StreamedSqlType::NVarcharMax,
            );
            let status = client
                .begin_sp_executesql(SELECT_STREAMED.to_string(), vec![streamed], ())
                .await?;
            assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
            // Far more than the session's send window lets out before the mock acknowledges.
            let value = vec![0x41; 1 << 20];
            return Ok(client.write_streamed_chunk(&value).now_or_never().is_none());
        }
        client.execute("SELECT WIDE".to_string(), ()).await?;
        let positioned = !matches!(
            self,
            Self::NextRowInto
                | Self::NextRow
                | Self::Advance
                | Self::AdvanceToRows
                | Self::CloseQuery
        );
        if positioned {
            assert!(client.next_row_cursor().await?);
        }
        let mut writer = DefaultRowWriter::new(2);
        Ok(match self {
            Self::NextRowInto => client.next_row_into(&mut writer).now_or_never().is_none(),
            Self::NextRowCursor => client.next_row_cursor().now_or_never().is_none(),
            Self::ReadRowColumn => client.read_row_column(1).now_or_never().is_none(),
            Self::ReadActivePlpChunk => {
                assert!(matches!(
                    client.read_row_column(0).await?,
                    CursorColumn::PlpStreaming { .. }
                ));
                let mut chunk = vec![0; 64 * 1024];
                let mut waited = false;
                // Each read that returns consumes what the window let through.
                for _ in 0..4096 {
                    if client
                        .read_active_plp_chunk(&mut chunk)
                        .now_or_never()
                        .is_none()
                    {
                        waited = true;
                        break;
                    }
                }
                waited
            }
            Self::FinishRowInto => client.finish_row_into(&mut writer).now_or_never().is_none(),
            Self::FinishRowPrefixInto => client
                .finish_row_prefix_into(1, &mut writer)
                .now_or_never()
                .is_none(),
            Self::PeekPastCurrentRow => client.peek_past_current_row().now_or_never().is_none(),
            Self::NextRow => client.next_row().now_or_never().is_none(),
            Self::Advance => client.advance().now_or_never().is_none(),
            Self::AdvanceToRows => client.advance_to_rows().now_or_never().is_none(),
            Self::CloseQuery => client.close_query().now_or_never().is_none(),
            Self::WriteStreamedChunk => unreachable!(),
        })
    }
}

const SELECT_STREAMED: &str = "SELECT 1 WHERE @v IS NOT NULL";

/// One row whose first column, a 4 MiB `varbinary(max)`, is wider than the
/// receive window a session starts with, so a read that crosses it waits on the
/// server mid-row; its second column is the `int` 42.
fn wide_row_response() -> QueryResponse {
    QueryResponse::new(
        vec![
            ColumnDefinition::new("blob", SqlDataType::VarBinaryMax),
            ColumnDefinition::new("v", SqlDataType::Int),
        ],
        vec![Row::new(vec![
            ColumnValue::VarBinaryMax(vec![vec![0xAB; 64 * 1024]; 64]),
            ColumnValue::Int(42),
        ])],
    )
}

/// Runs one row of the dropped-mid-response column on a connection of its own
/// and returns what went wrong, if anything. `command_first` runs the next
/// command before any read; otherwise a read comes first and must report the
/// interruption.
async fn continuing_call_dropped(call: ContinuingCall, command_first: bool) -> Option<String> {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT WIDE", wide_row_response());
        reg.register("SELECT 9", int_rows_response("v", &[9]));
        reg.register(SELECT_STREAMED, int_rows_response("v", &[1]));
        // Answers the environment resync that a session settled unread calls for.
        reg.register(ENV_PROBE, env_probe_response("master", "us_english"));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let waited = call.drop_mid_response(&mut client).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while client.active_mars_request_count() != 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let settled = client
        .mars_unparsed_settlements()
        .map(|s| (s.attentions, s.withdrawals));
    let expected = if call == ContinuingCall::WriteStreamedChunk {
        (0, 1)
    } else {
        (1, 0)
    };
    let reported = if command_first {
        true
    } else {
        let next = tokio::time::timeout(Duration::from_secs(5), client.next_row_cursor()).await;
        matches!(&next, Ok(Err(Error::UsageError(message))) if message.contains("interrupted"))
    };
    let next = tokio::time::timeout(Duration::from_secs(5), async {
        client.execute("SELECT 9".to_string(), ()).await?;
        let row = client.next_row().await?;
        client.close_query().await?;
        Ok::<_, Error>(row)
    })
    .await;
    let seen = (
        matches!(&waited, Ok(true)),
        client.active_mars_request_count(),
        settled == Some(expected),
        reported,
        matches!(&next, Ok(Ok(Some(row))) if expect_int(row) == 9),
        client.is_connection_dead(),
    );
    let _ = client.close_connection().await;
    let smp = first_smp_details(&store).await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let clean = smp.protocol_violations.is_empty() && smp.fins_on_active_requests.is_empty();
    (seen != (true, 0, true, true, true, false) || !clean).then(|| {
        format!(
            "{call:?} (command first: {command_first}): (waited, active, settled {expected:?}, \
             reported, next command, dead) = {seen:?} after {waited:?}; settlements {settled:?}; \
             next command {next:?}; violations {:?}, FINs on active requests {:?}",
            smp.protocol_violations, smp.fins_on_active_requests
        )
    })
}

/// A primary call dropped while it waits on the server mid-response took its
/// parser or send state with it, though its result set or streamed parameter
/// was open, so nothing left could read the rest of that response. Its session
/// is settled at once, as a dropped command's is: the request is cancelled with
/// ATTENTION and read to its acknowledgement without parsing, or a partly sent
/// message is withdrawn. The next read reports the interruption, unless a new
/// command comes first; the next command runs, and the connection stays alive.
/// A call that returns keeps its result set and its session.
#[tokio::test]
async fn mock_mars_primary_call_dropped_mid_response_settles_its_session() {
    // Each row's future is large; boxed one at a time, the rows never sit on the stack together.
    let failures: Vec<String> = futures::future::join_all(
        ContinuingCall::ALL
            .iter()
            .enumerate()
            .map(|(row, &call)| Box::pin(continuing_call_dropped(call, row % 2 == 0))),
    )
    .await
    .into_iter()
    .flatten()
    .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A call on the session client a request hands out (`acquire_session_mut`),
/// dropped mid-row, leaves that client marked interrupted, as the request's own
/// calls do: the request's next read settles the session with ATTENTION and
/// reports the interruption, and its next command runs.
#[tokio::test]
async fn mock_mars_request_session_call_dropped_mid_response_is_settled_by_the_request() {
    use futures::FutureExt;
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT WIDE", wide_row_response());
        reg.register("SELECT 9", int_rows_response("v", &[9]));
        reg.register(ENV_PROBE, env_probe_response("master", "us_english"));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut request = client.create_request().unwrap();
    {
        let session = request.acquire_session_mut(true, None, None).await.unwrap();
        session
            .execute("SELECT WIDE".to_string(), ())
            .await
            .unwrap();
        assert!(session.next_row_cursor().await.unwrap());
        assert!(
            session.read_row_column(1).now_or_never().is_none(),
            "column 1 lies past 4 MiB the receive window has not let through"
        );
    }
    let next = tokio::time::timeout(Duration::from_secs(5), request.next_row_cursor()).await;
    assert!(
        matches!(&next, Ok(Err(Error::UsageError(message))) if message.contains("interrupted")),
        "{next:?}"
    );
    client.wait_for_mars_idle(Some(5), None).await.unwrap();
    assert_eq!(client.mars_unparsed_settlements().unwrap().attentions, 1);
    request.execute("SELECT 9".to_string(), ()).await.unwrap();
    assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 9);
    request.close_query().await.unwrap();
    assert!(!client.is_connection_dead());

    drop(request);
    client.close_connection().await.unwrap();
    let smp = first_smp_details(&store).await;
    assert!(smp.protocol_violations.is_empty(), "{smp:?}");
    assert!(smp.fins_on_active_requests.is_empty(), "{smp:?}");
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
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
    let cancel = cancel_once_received(&store).await;
    // Dropped once its ATTENTION reached the server, which acknowledges it 2 s later.
    let interrupted = drop_once(
        &store,
        |smp| smp.tds_packets.iter().any(|p| p.packet_type == 0x06),
        request.execute(
            "SELECT SLOW".to_string(),
            ExecuteOptions {
                cancel: Some(&cancel),
                ..Default::default()
            },
        ),
    )
    .await;
    assert!(interrupted.is_none(), "the acknowledgement is delayed");
    let smp = first_smp_details(&store).await;
    assert!(smp.fin_sids.is_empty(), "{smp:?}");
    drop(request);
    assert!(client.is_connection_dead());

    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    assert!(objections.is_empty(), "{objections:?}");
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
    let objections = mock_objections(&store).await;
    assert!(objections.is_empty(), "{objections:?}");
    let smp = first_smp_details(&store).await;
    let attentions = smp
        .tds_packets
        .iter()
        .filter(|p| p.packet_type == 0x06)
        .count();
    assert_eq!(attentions, 1, "{smp:?}");
    assert!(smp.fin_sids.is_empty(), "{smp:?}");
}

/// A leased session's BEGIN dropped after it went out and before its response
/// was read may have begun the connection-wide transaction unseen: settling
/// the session skips the response, so the client would go on with no
/// transaction while the server runs the next requests inside one. The
/// connection is retired before the transaction lock is released, as on the
/// shared path, so a sibling's request fails instead of reaching the server.
#[tokio::test]
async fn mock_mars_leased_begin_dropped_before_its_response_retires_the_connection() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows_response("v", &[1]));
        reg.register(ENV_PROBE, env_probe_response("master", "us_english"));
        reg.register(
            mssql_mock_tds::TM_BEGIN_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_millis(500)),
        );
    }
    let client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut sibling = client.create_request().unwrap();
    let handle = client.mars_handle().unwrap();
    let mut lease = handle.acquire_session(false, None, None).await.unwrap();
    let begin_sent = wait_for_smp_details(&store, |smp| {
        smp.tds_packets.iter().any(|p| p.packet_type == 0x0E)
    });
    tokio::select! {
        begun = lease.begin_transaction(TransactionIsolationLevel::ReadCommitted, None) => {
            panic!("the BEGIN's response is delayed: {begun:?}")
        }
        _ = begin_sent => {}
    }
    lease.release();

    let ran = sibling.execute("SELECT 1".to_string(), ()).await;
    assert!(matches!(ran, Err(Error::ConnectionClosed(_))), "{ran:?}");
    assert!(client.is_connection_dead());
    let smp = first_smp_details(&store).await;
    assert!(
        smp.tds_packets.iter().all(|p| p.packet_type != 0x01),
        "a request reached the server after the BEGIN: {:?}",
        smp.tds_packets
    );

    drop(sibling);
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A one-column INT bulk-copy row that, given a gate, signals when it is
/// reached and then waits before it is written.
struct GatedIntRow {
    value: i32,
    gate: Option<(
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    )>,
}

#[async_trait::async_trait]
impl mssql_tds::connection::bulk_copy::BulkLoadRow for GatedIntRow {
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

fn int_destination() -> Vec<mssql_tds::datatypes::bulk_copy_metadata::BulkCopyColumnMetadata> {
    use mssql_tds::datatypes::bulk_copy_metadata::{BulkCopyColumnMetadata, SqlDbType};
    vec![BulkCopyColumnMetadata::new(
        "id",
        SqlDbType::Int,
        SqlDbType::Int.to_tds_type(),
    )]
}

/// The packet types of the requests that carried a transaction descriptor
/// other than 0 in their `ALL_HEADERS` (`MS-TDS 2.2.5.3.2`), in arrival order.
async fn requests_in_a_transaction(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) -> Vec<u8> {
    first_smp_details(store)
        .await
        .tds_packets
        .iter()
        .filter(|p| {
            p.transaction_descriptor
                .is_some_and(|(descriptor, _)| descriptor != 0)
        })
        .map(|p| p.packet_type)
        .collect()
}

/// A bulk copy's internal transaction is connection-wide, so its claim on the
/// connection ends only with the transaction. A batch whose future is dropped
/// after its transaction began, on the primary client or on a request, retires
/// the connection: a sibling request must not run inside a transaction no one
/// will finish, or commit the batch's partial rows. Only the batch's own
/// `INSERT BULK` may carry the transaction.
#[tokio::test]
async fn mock_mars_dropped_bulk_copy_retires_the_connection_its_transaction_holds() {
    for on_request in [false, true] {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        registry
            .lock()
            .await
            .register("SELECT 1", int_rows_response("v", &[1]));
        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        let mut sibling = client.create_request().unwrap();
        let mut owner = client.create_request().unwrap();
        let reached = std::sync::Arc::new(tokio::sync::Notify::new());
        let gate = Some((
            std::sync::Arc::clone(&reached),
            std::sync::Arc::new(tokio::sync::Notify::new()),
        ));
        {
            let bulk = if on_request {
                owner.bulk_copy("dbo.t").await.unwrap()
            } else {
                mssql_tds::connection::bulk_copy::BulkCopy::new(&mut client, "dbo.t")
            };
            let mut bulk = bulk
                .use_internal_transaction(true)
                .with_destination_metadata_for_test(int_destination());
            tokio::select! {
                copied = bulk.write_to_server_zerocopy([GatedIntRow { value: 1, gate }]) => {
                    panic!("on a request: {on_request}: the row is held: {copied:?}")
                }
                _ = reached.notified() => {}
            }
        }

        let ran = sibling.execute("SELECT 1".to_string(), ()).await;
        assert!(
            matches!(ran, Err(Error::ConnectionClosed(_))),
            "on a request: {on_request}: {ran:?}"
        );
        assert_eq!(
            requests_in_a_transaction(&store).await,
            [0x01],
            "on a request: {on_request}: only the INSERT BULK runs in the batch's transaction"
        );

        drop((sibling, owner, client));
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
    }
}

/// A batch's claim retires the connection only if the batch returns with its
/// transaction still open. A batch that commits ends the claim cleanly, and a
/// sibling then runs outside any transaction. A batch whose COMMIT fails without
/// ending the transaction returns with it open: without an operation deadline
/// the bulk copy leaves the rollback to its caller, as on a plain connection.
/// Under MARS a sibling would then run inside it once the claim ended, so the
/// connection is retired.
#[tokio::test]
async fn mock_mars_bulk_copy_returning_with_its_transaction_open_retires_the_connection() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    registry
        .lock()
        .await
        .register("SELECT 1", int_rows_response("v", &[1]));
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut sibling = client.create_request().unwrap();
    let copy = async |client: &mut TdsClient| {
        mssql_tds::connection::bulk_copy::BulkCopy::new(client, "dbo.t")
            .use_internal_transaction(true)
            .with_destination_metadata_for_test(int_destination())
            .write_to_server_zerocopy([GatedIntRow {
                value: 1,
                gate: None,
            }])
            .await
    };

    copy(&mut client).await.unwrap();
    assert_eq!(
        sibling.execute("SELECT 1".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    sibling.close_query().await.unwrap();

    registry.lock().await.register(
        mssql_mock_tds::TM_COMMIT_ERROR_KEY,
        QueryResponse::new(Vec::new(), Vec::new()),
    );
    let copied = copy(&mut client).await;
    assert!(
        matches!(copied, Err(Error::SqlServerError { .. })),
        "{copied:?}"
    );
    let ran = sibling.execute("SELECT 1".to_string(), ()).await;
    assert!(matches!(ran, Err(Error::ConnectionClosed(_))), "{ran:?}");
    assert_eq!(
        requests_in_a_transaction(&store).await,
        [0x01, 0x0E, 0x01, 0x0E],
        "only each batch's INSERT BULK and COMMIT run in its transaction"
    );

    drop((sibling, client));
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// A MARS primary gives its session back where a cursor RPC's response ends,
/// so a request's bulk copy can then claim the connection for its internal
/// transaction: a closed cursor leaves no request active.
#[tokio::test]
async fn mock_mars_request_bulk_copy_claims_the_connection_after_a_primary_cursor_close() {
    use mssql_tds::connection::cursor_ops::CursorClient;

    let (addr, _registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.cursor_close(1, None, None).await.unwrap();

    let mut request = client.create_request().unwrap();
    let copied = request
        .bulk_copy("dbo.t")
        .await
        .unwrap()
        .use_internal_transaction(true)
        .with_destination_metadata_for_test(int_destination())
        .write_to_server_zerocopy([GatedIntRow {
            value: 1,
            gate: None,
        }])
        .await;
    assert!(copied.is_ok(), "{copied:?}");
    assert_eq!(
        requests_in_a_transaction(&store).await,
        [0x01, 0x0E],
        "the batch's INSERT BULK and COMMIT run in its transaction"
    );

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// `(packet type, transaction descriptor)` of each request the connection that
/// session recovery opened received, in order (`MS-TDS 2.2.5.3.2`).
async fn requests_on_the_recovered_connection(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) -> Vec<(u8, u64)> {
    let guard = store.lock().await;
    let recovered = guard
        .all()
        .keys()
        .copied()
        .find(|&id| guard.login_details(id).is_some_and(|d| d.recovery_login))
        .expect("a recovery login");
    let smp = guard.smp_details(recovered).expect("smp details");
    assert!(
        smp.protocol_violations.is_empty(),
        "SMP protocol violations on recovered connection {recovered}: {:?}",
        smp.protocol_violations
    );
    smp.tds_packets
        .iter()
        .filter_map(|p| p.transaction_descriptor.map(|(d, _)| (p.packet_type, d)))
        .collect()
}

fn is_revoked<T>(result: &mssql_tds::core::TdsResult<T>) -> bool {
    matches!(result, Err(Error::UsageError(message)) if message.contains("revoked"))
}

/// How a test ends the connection's transaction. The `*_shared` calls are
/// py-core's `commit` and `rollback` under MARS and mssql-rs's; the primary
/// client's are mssql-js's, mssql-odbc's and py-core's async close.
#[derive(Debug, Clone, Copy)]
enum TransactionEnd {
    CommitShared,
    RollbackShared,
    Commit,
    Rollback,
}

/// A request whose BEGIN recovers an idle broken connection is the request that
/// recovered it, as one whose command does: it stays bound to the recovered
/// connection and runs its next command in the transaction it began, while a
/// request created before the recovery stays revoked and sends nothing. That
/// transaction is the connection's: a request created after the recovery joins
/// it, and the connection's COMMIT or ROLLBACK, as each binding sends it, ends
/// it. On both BEGIN entry points.
#[tokio::test]
async fn mock_mars_request_begin_that_recovers_the_connection_keeps_its_request() {
    for (if_none, end) in [
        (true, TransactionEnd::CommitShared),
        (false, TransactionEnd::Commit),
        (true, TransactionEnd::RollbackShared),
        (false, TransactionEnd::Rollback),
    ] {
        let row = format!("if none: {if_none}, {end:?}");
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT 1", int_rows_response("v", &[1]));
            reg.set_session_recovery(true);
        }
        let mut ctx = mars_context(addr);
        ctx.connect_retry_count = 1;
        ctx.connect_retry_interval = 0;
        let mut client = connect_client(ctx, addr).await.expect("MARS connect");
        let mut request = client.create_request().unwrap();
        let mut sibling = client.create_request().unwrap();
        client.abort_mars_transport();
        assert!(client.mars_awaits_recovery());

        if if_none {
            assert!(
                request
                    .begin_transaction_if_none(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await
                    .unwrap()
            );
        } else {
            request
                .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .unwrap();
        }
        assert_eq!(client.connection_recovery_count(), 1, "{row}");
        assert!(client.has_active_transaction(), "{row}");

        let read = async |request: &mut mssql_tds::connection::tds_client::TdsRequest| {
            request.execute("SELECT 1".to_string(), ()).await?;
            let row = request.next_row().await?.expect("a row");
            request.close_query().await?;
            Ok::<_, Error>(expect_int(&row))
        };
        let ran = read(&mut request).await;
        assert!(matches!(ran, Ok(1)), "{row}: {ran:?}");
        let mut late = client.create_request().unwrap();
        assert_eq!(
            request.checkout_generation(),
            late.checkout_generation(),
            "{row}: the BEGIN bound its request to the recovered connection"
        );
        assert!(
            !late
                .begin_transaction_if_none(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .unwrap(),
            "{row}: a request created after the recovery joins the transaction"
        );
        assert!(matches!(read(&mut late).await, Ok(1)), "{row}");
        let stale = sibling.execute("SELECT 1".to_string(), ()).await;
        assert!(is_revoked(&stale), "{row}: {stale:?}");
        match end {
            TransactionEnd::CommitShared => client.commit_transaction_shared(None, ()).await,
            TransactionEnd::RollbackShared => client.rollback_transaction_shared(None, ()).await,
            TransactionEnd::Commit => client.commit_transaction(None, None).await,
            TransactionEnd::Rollback => client.rollback_transaction(None, None).await,
        }
        .unwrap();
        assert!(!client.has_active_transaction(), "{row}");

        // MS-TDS 2.2.5.3.2: the BEGIN goes out in autocommit mode, so with descriptor 0.
        let record = requests_on_the_recovered_connection(&store).await;
        assert!(
            matches!(
                record.as_slice(),
                [(0x0E, 0), (0x01, a), (0x01, b), (0x0E, c)] if *a != 0 && a == b && b == c
            ),
            "{row}: the BEGIN, both requests' batches and the transaction's end, under one \
             descriptor, and nothing from the revoked request: {record:?}"
        );

        drop((request, sibling, late));
        let _ = client.close_connection().await;
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
    }
}

/// Of two requests whose BEGINs find an idle broken connection together, only
/// the one that recovers it is rebound. The other was created before the
/// recovery: it is refused as revoked once the connection is recovered, even
/// though its own check passed while the recovery ran, and sends nothing. On
/// both BEGIN entry points.
#[tokio::test]
async fn mock_mars_requests_beginning_together_rebind_only_the_one_that_recovers() {
    for if_none in [true, false] {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT 1", int_rows_response("v", &[1]));
            reg.set_session_recovery(true);
        }
        let mut ctx = mars_context(addr);
        ctx.connect_retry_count = 1;
        ctx.connect_retry_interval = 0;
        let mut client = connect_client(ctx, addr).await.expect("MARS connect");
        let mut first = client.create_request().unwrap();
        let mut second = client.create_request().unwrap();
        client.abort_mars_transport();
        assert!(client.mars_awaits_recovery());

        let begin = async |request: &mut mssql_tds::connection::tds_client::TdsRequest| {
            let isolation = TransactionIsolationLevel::ReadCommitted;
            if if_none {
                request.begin_transaction_if_none(isolation, None, ()).await
            } else {
                request
                    .begin_transaction_with_options(isolation, None, ())
                    .await
                    .map(|()| true)
            }
        };
        // Each BEGIN checks its generation before either yields to the recovery's I/O.
        let (began_first, began_second) = tokio::join!(begin(&mut first), begin(&mut second));
        assert_eq!(client.connection_recovery_count(), 1, "if none: {if_none}");
        let (recovered, refused) = match (&began_first, &began_second) {
            (Ok(true), other) if is_revoked(other) => (&mut first, &mut second),
            (other, Ok(true)) if is_revoked(other) => (&mut second, &mut first),
            _ => panic!(
                "if none: {if_none}: one BEGIN recovers and begins, the other is revoked: \
                 {began_first:?}, {began_second:?}"
            ),
        };
        recovered.execute("SELECT 1".to_string(), ()).await.unwrap();
        recovered.close_query().await.unwrap();
        let stale = refused.execute("SELECT 1".to_string(), ()).await;
        assert!(is_revoked(&stale), "if none: {if_none}: {stale:?}");
        let record = requests_on_the_recovered_connection(&store).await;
        assert!(
            matches!(record.as_slice(), [(0x0E, 0), (0x01, descriptor)] if *descriptor != 0),
            "if none: {if_none}: one BEGIN and the recovering request's batch in its \
             transaction: {record:?}"
        );

        client.commit_transaction_shared(None, ()).await.unwrap();
        drop((first, second));
        let _ = client.close_connection().await;
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
    }
}

/// A request reports whether it can still run a command without running one.
/// It is current while idle, also while its connection, broken while idle,
/// waits for a command to recover it. A sibling's recovery revokes it, and a
/// closed connection ends every request. Its next command agrees each time.
#[tokio::test]
async fn mock_mars_request_reports_whether_a_recovery_or_close_revoked_it() {
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows_response("v", &[1]));
        reg.set_session_recovery(true);
    }
    let mut ctx = mars_context(addr);
    ctx.connect_retry_count = 1;
    ctx.connect_retry_interval = 0;
    let mut client = connect_client(ctx, addr).await.expect("MARS connect");
    let mut recovering = client.create_request().unwrap();
    let mut sibling = client.create_request().unwrap();
    assert!(
        sibling.is_generation_current(),
        "an idle request is current"
    );

    client.abort_mars_transport();
    assert!(client.mars_awaits_recovery());
    assert!(
        sibling.is_generation_current(),
        "a command recovers a connection broken while idle"
    );
    recovering
        .execute("SELECT 1".to_string(), ())
        .await
        .unwrap();
    recovering.close_query().await.unwrap();
    assert_eq!(client.connection_recovery_count(), 1);
    assert!(
        recovering.is_generation_current(),
        "the recovery rebound its request"
    );
    assert!(
        !sibling.is_generation_current(),
        "a sibling's recovery revoked it"
    );
    assert!(is_revoked(
        &sibling.execute("SELECT 1".to_string(), ()).await
    ));

    client.close_connection().await.unwrap();
    assert!(
        !recovering.is_generation_current(),
        "a closed connection ends it"
    );
    assert!(matches!(
        recovering.execute("SELECT 1".to_string(), ()).await,
        Err(Error::ConnectionClosed(_))
    ));
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// For `has_run_alone()`, the primary client's request is its latest command,
/// from that command's admission. A SET it ran alone is final once its response
/// has ended; a sibling admitted while it ran or after it, a sibling running at
/// its admission, or a transaction request it sends on a session of its own
/// overlaps it, until its next command is admitted alone (`MS-TDS 2.2.7.9`
/// under MARS, see `docs/protocols/spec-ambiguities.md`).
#[tokio::test]
async fn mock_mars_primary_has_run_alone_until_another_request_overlaps_its_command() {
    const SET: &str = "SET TEXTSIZE 2147483647";
    const TWO_ROWS: &str = "SELECT 1 UNION ALL SELECT 2";
    let (addr, registry, _store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        // The mock's answer without a result set: a final DONE.
        reg.set_update_count(SET, 0);
        reg.register("SELECT 1", int_rows_response("v", &[1]));
        reg.register(TWO_ROWS, int_rows_response("v", &[1, 2]));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut sibling = client.create_request().unwrap();
    let read = async |request: &mut mssql_tds::connection::tds_client::TdsRequest| {
        request.execute("SELECT 1".to_string(), ()).await?;
        while request.next_row().await?.is_some() {}
        request.close_query().await
    };

    client.execute(SET.to_string(), ()).await.unwrap();
    assert!(client.has_run_alone(), "a SET run alone");
    read(&mut sibling).await.unwrap();
    assert!(!client.has_run_alone(), "a sibling admitted after it");

    client.execute(SET.to_string(), ()).await.unwrap();
    assert!(client.has_run_alone(), "the next command, admitted alone");
    assert_eq!(
        client.execute(TWO_ROWS.to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    client.next_row().await.unwrap().expect("a row");
    read(&mut sibling).await.unwrap();
    while client.next_row().await.unwrap().is_some() {}
    assert!(!client.has_run_alone(), "a sibling admitted while it ran");

    sibling.execute(TWO_ROWS.to_string(), ()).await.unwrap();
    client.execute(SET.to_string(), ()).await.unwrap();
    assert!(
        !client.has_run_alone(),
        "a sibling running at its admission"
    );
    while sibling.next_row().await.unwrap().is_some() {}
    sibling.close_query().await.unwrap();

    client.execute(SET.to_string(), ()).await.unwrap();
    assert!(client.has_run_alone(), "alone again");
    client
        .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
        .await
        .unwrap();
    assert!(!client.has_run_alone(), "its own transaction request");
    client.commit_transaction(None, None).await.unwrap();

    drop(sibling);
    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
}

/// How a call on a MARS primary fails once it was admitted: the error-exit
/// column of [`SendEntryPoint`]'s sweep.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ErrorExit {
    /// The server answers with an error, which the call returns once it has
    /// read the response's final DONE (`MS-TDS 2.2.7.6`).
    ServerErrorAfterFinalDone,
    /// A bulk copy's `INSERT BULK` preamble is answered with an error.
    RejectedPreamble,
    /// Part of the request was on the wire when it failed, so it was withdrawn
    /// with `EOM | IGNORE`, which the server answered (`MS-TDS 2.2.1.7`).
    CompletedWithdrawal,
    /// The call fails after its admission and before it sends anything: its
    /// wait for the transaction lock, which a request's BEGIN holds, times out.
    FailureBeforeTheSend,
    /// The response does not arrive within the command's timeout, so the call
    /// cancels it with `ATTENTION` and returns once it is acknowledged.
    ResponseTimeout,
    /// The caller's cancel handle fires while the call waits for its response.
    Cancelled,
    /// The caller drops the call's future while it waits for the transaction lock.
    DroppedBeforeTheSend,
    /// The caller drops the call's future while it waits for its response.
    DroppedAwaitingTheResponse,
}

impl ErrorExit {
    fn failed_this_way(self, error: &Error) -> bool {
        match self {
            Self::ServerErrorAfterFinalDone | Self::RejectedPreamble => {
                matches!(error, Error::SqlServerError { .. })
            }
            Self::CompletedWithdrawal => matches!(
                error,
                Error::OperationCancelledError(_) | Error::UsageError(_)
            ),
            Self::FailureBeforeTheSend | Self::ResponseTimeout => {
                matches!(error, Error::TimeoutError(_))
            }
            Self::Cancelled => matches!(error, Error::OperationCancelledError(_)),
            Self::DroppedBeforeTheSend | Self::DroppedAwaitingTheResponse => false,
        }
    }

    fn drops_the_call(self) -> bool {
        matches!(
            self,
            Self::DroppedBeforeTheSend | Self::DroppedAwaitingTheResponse
        )
    }

    fn holds_the_transaction_lock(self) -> bool {
        matches!(
            self,
            Self::FailureBeforeTheSend | Self::DroppedBeforeTheSend
        )
    }

    /// Whether the exit cancels a request the server received, which takes an
    /// `ATTENTION` (`MS-TDS 2.2.1.7`). A cancellation, timeout or drop that comes
    /// before the send fails the call the same way without one, and so does an
    /// exit before the send that comes after it with one: either is another exit
    /// than the row names.
    fn cancels_a_sent_request(self) -> bool {
        matches!(
            self,
            Self::ResponseTimeout | Self::Cancelled | Self::DroppedAwaitingTheResponse
        )
    }
}

/// Each way an entry point of the sweep fails once admitted that the mock can
/// make happen: a server error on every entry point whose request carries the
/// statement it runs, a withdrawal on each path that can withdraw a request
/// mid-message, and a timeout on each path that takes the transaction lock.
const ERROR_EXITS: [(SendEntryPoint, ErrorExit); 42] = [
    (
        SendEntryPoint::Execute,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        SendEntryPoint::InitializeSession,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        SendEntryPoint::SpExecuteSql,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        SendEntryPoint::StreamedSpExecuteSql,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        SendEntryPoint::StoredProcedure,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        SendEntryPoint::Prepared,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        SendEntryPoint::CursorOpen,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        SendEntryPoint::CursorPrepExec,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        SendEntryPoint::CursorPrepare,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        SendEntryPoint::CursorExecute,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        SendEntryPoint::TestUtilPrepare,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (SendEntryPoint::BulkCopy, ErrorExit::RejectedPreamble),
    (
        SendEntryPoint::BulkCopyInternalTransaction,
        ErrorExit::RejectedPreamble,
    ),
    (SendEntryPoint::BulkCopy, ErrorExit::CompletedWithdrawal),
    (
        SendEntryPoint::BulkCopyInternalTransaction,
        ErrorExit::CompletedWithdrawal,
    ),
    (
        SendEntryPoint::StreamedSpExecuteSql,
        ErrorExit::CompletedWithdrawal,
    ),
    (
        SendEntryPoint::StreamedPrepared,
        ErrorExit::CompletedWithdrawal,
    ),
    (SendEntryPoint::Execute, ErrorExit::FailureBeforeTheSend),
    (
        SendEntryPoint::SpExecuteSql,
        ErrorExit::FailureBeforeTheSend,
    ),
    (
        SendEntryPoint::StreamedSpExecuteSql,
        ErrorExit::FailureBeforeTheSend,
    ),
    (
        SendEntryPoint::StoredProcedure,
        ErrorExit::FailureBeforeTheSend,
    ),
    (SendEntryPoint::Prepared, ErrorExit::FailureBeforeTheSend),
    (SendEntryPoint::CursorOpen, ErrorExit::FailureBeforeTheSend),
    (SendEntryPoint::CursorFetch, ErrorExit::FailureBeforeTheSend),
    (SendEntryPoint::CursorClose, ErrorExit::FailureBeforeTheSend),
    (SendEntryPoint::BulkCopy, ErrorExit::FailureBeforeTheSend),
    (
        SendEntryPoint::TestUtilPrepare,
        ErrorExit::FailureBeforeTheSend,
    ),
    (SendEntryPoint::Execute, ErrorExit::ResponseTimeout),
    (SendEntryPoint::SpExecuteSql, ErrorExit::ResponseTimeout),
    (SendEntryPoint::StoredProcedure, ErrorExit::ResponseTimeout),
    (SendEntryPoint::Prepared, ErrorExit::ResponseTimeout),
    (SendEntryPoint::CursorOpen, ErrorExit::ResponseTimeout),
    (SendEntryPoint::Execute, ErrorExit::Cancelled),
    (SendEntryPoint::SpExecuteSql, ErrorExit::Cancelled),
    (SendEntryPoint::CursorOpen, ErrorExit::Cancelled),
    (SendEntryPoint::Execute, ErrorExit::DroppedBeforeTheSend),
    (
        SendEntryPoint::SpExecuteSql,
        ErrorExit::DroppedBeforeTheSend,
    ),
    (SendEntryPoint::CursorOpen, ErrorExit::DroppedBeforeTheSend),
    (SendEntryPoint::BulkCopy, ErrorExit::DroppedBeforeTheSend),
    (
        SendEntryPoint::Execute,
        ErrorExit::DroppedAwaitingTheResponse,
    ),
    (
        SendEntryPoint::SpExecuteSql,
        ErrorExit::DroppedAwaitingTheResponse,
    ),
    (
        SendEntryPoint::CursorOpen,
        ErrorExit::DroppedAwaitingTheResponse,
    ),
];

impl SendEntryPoint {
    /// Calls this entry point so that it fails through `exit`, as a caller would.
    async fn fail_through(
        self,
        exit: ErrorExit,
        client: &mut TdsClient,
        store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    ) -> mssql_tds::core::TdsResult<()> {
        use mssql_tds::connection::bulk_copy::BulkCopy;
        use mssql_tds::connection::cursor_ops::CursorClient;
        use mssql_tds::connection::tds_client::{PreparedStatement, StreamedParamStatus};
        use mssql_tds::cursor::{CursorConcurrency, CursorScrollOption, FetchDirection};
        use mssql_tds::datatypes::sql_string::SqlString;
        use mssql_tds::datatypes::sqltypes::SqlType;
        use mssql_tds::message::parameters::rpc_parameters::{
            RpcParameter, StatusFlags, StreamedSqlType,
        };
        let streamed = || {
            RpcParameter::data_at_exec(
                Some("@v".to_string()),
                StatusFlags::NONE,
                StreamedSqlType::NVarcharMax,
            )
        };
        // Shorter than the BEGIN holding the transaction lock.
        let short = || ExecuteOptions {
            timeout: Some(1),
            ..Default::default()
        };
        let (scroll, concurrency) = (
            CursorScrollOption::FORWARD_ONLY,
            CursorConcurrency::READONLY,
        );
        let mut cancel = CancelHandle::new();
        // A configured budget is what lets a cancelled write withdraw the
        // request, rather than only stop waiting for it.
        cancel.set_cancel_timeout_secs(5);
        let cancellable = || ExecuteOptions {
            cancel: Some(&cancel),
            ..Default::default()
        };
        // Fires while the call waits for its "SLOW" response.
        let cancel_soon = if exit == ErrorExit::Cancelled {
            cancel_once_received(store).await
        } else {
            CancelHandle::new()
        };
        let cancelled_soon = || ExecuteOptions {
            cancel: Some(&cancel_soon),
            ..Default::default()
        };
        let mut orphaned = None;
        let one_row = || {
            [GatedIntRow {
                value: 1,
                gate: None,
            }]
        };
        fn bulk_copy(client: &mut TdsClient, internal: bool) -> BulkCopy<'_> {
            BulkCopy::new(client, "dbo.t")
                .use_internal_transaction(internal)
                .with_destination_metadata_for_test(int_destination())
        }
        let internal = matches!(self, Self::BulkCopyInternalTransaction);
        match (self, exit) {
            // The error ends the batch's second result, which the read path reaches.
            (Self::Execute, ErrorExit::ServerErrorAfterFinalDone) => {
                client
                    .execute("SELECT 1; SELECT FAIL".to_string(), ())
                    .await?;
                drain_results(client).await
            }
            (Self::InitializeSession, ErrorExit::ServerErrorAfterFinalDone) => {
                client
                    .initialize_session(TransactionIsolationLevel::ReadCommitted, ())
                    .await
            }
            (Self::SpExecuteSql, ErrorExit::ServerErrorAfterFinalDone) => {
                client
                    .execute_sp_executesql("SELECT FAIL".to_string(), Vec::new(), ())
                    .await?;
                drain_results(client).await
            }
            (Self::StreamedSpExecuteSql, ErrorExit::ServerErrorAfterFinalDone) => {
                client
                    .begin_sp_executesql(
                        "SELECT FAIL WHERE @v IS NOT NULL".to_string(),
                        vec![streamed()],
                        (),
                    )
                    .await?;
                client.write_streamed_chunk(&[0x41, 0x00]).await?;
                client.end_streamed_param().await?;
                drain_results(client).await
            }
            (Self::StoredProcedure, ErrorExit::ServerErrorAfterFinalDone) => {
                client
                    .execute_stored_procedure("DBO.FAIL".to_string(), None, None, ())
                    .await?;
                drain_results(client).await
            }
            (Self::Prepared, ErrorExit::ServerErrorAfterFinalDone) => {
                let mut statement = PreparedStatement::new("SELECT FAIL");
                client
                    .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
                    .await?;
                drain_results(client).await
            }
            (Self::CursorOpen, ErrorExit::ServerErrorAfterFinalDone) => client
                .cursor_open("SELECT FAIL", scroll, concurrency, 0, None, None)
                .await
                .map(|_| ()),
            (Self::CursorPrepExec, ErrorExit::ServerErrorAfterFinalDone) => client
                .cursor_prepexec(
                    "SELECT FAIL",
                    Vec::new(),
                    scroll,
                    concurrency,
                    0,
                    None,
                    None,
                )
                .await
                .map(|_| ()),
            (Self::CursorPrepare, ErrorExit::ServerErrorAfterFinalDone) => client
                .cursor_prepare("SELECT FAIL", "", scroll, concurrency, None, None)
                .await
                .map(|_| ()),
            (Self::CursorExecute, ErrorExit::ServerErrorAfterFinalDone) => client
                .cursor_execute(
                    1,
                    vec![RpcParameter::new(
                        Some("@v".to_string()),
                        StatusFlags::NONE,
                        SqlType::NVarchar(
                            Some(SqlString::from_utf8_string("SELECT FAIL".to_string())),
                            11,
                        ),
                    )],
                    scroll,
                    concurrency,
                    0,
                    None,
                    None,
                )
                .await
                .map(|_| ()),
            (Self::TestUtilPrepare, ErrorExit::ServerErrorAfterFinalDone) => client
                .execute_sp_prepare_for_test("SELECT FAIL".to_string(), Vec::new(), ())
                .await
                .map(|_| ()),
            (Self::BulkCopy | Self::BulkCopyInternalTransaction, ErrorExit::RejectedPreamble) => {
                bulk_copy(client, internal)
                    .write_to_server_zerocopy(one_row())
                    .await
                    .map(|_| ())
            }
            // Rows filling more than a packet, then a failing row source.
            (
                Self::BulkCopy | Self::BulkCopyInternalTransaction,
                ErrorExit::CompletedWithdrawal,
            ) => {
                let rows = (0..2_000)
                    .map(|value| Ok(GatedIntRow { value, gate: None }))
                    .chain(std::iter::once(Err(Error::UsageError(
                        "the row source failed".to_string(),
                    ))));
                bulk_copy(client, internal)
                    .try_write_to_server_zerocopy(rows)
                    .await
                    .map(|_| ())
            }
            // More than a packet of the value is on the wire when the write is cancelled.
            (
                Self::StreamedSpExecuteSql | Self::StreamedPrepared,
                ErrorExit::CompletedWithdrawal,
            ) => {
                let sql = "SELECT 1 WHERE @v IS NOT NULL";
                let mut statement = PreparedStatement::new(sql);
                let status = if matches!(self, Self::StreamedPrepared) {
                    client
                        .begin_execute_prepared(
                            &mut statement,
                            vec![streamed()],
                            &mut orphaned,
                            cancellable(),
                        )
                        .await?
                } else {
                    client
                        .begin_sp_executesql(sql.to_string(), vec![streamed()], cancellable())
                        .await?
                };
                assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
                client.write_streamed_chunk(&[0x41; 20_000]).await?;
                cancel.cancel();
                client.write_streamed_chunk(&[0x41, 0x00]).await
            }
            (Self::Execute, ErrorExit::FailureBeforeTheSend) => {
                client.execute("SELECT 1".to_string(), short()).await?;
                drain_results(client).await
            }
            (Self::SpExecuteSql, ErrorExit::FailureBeforeTheSend) => {
                client
                    .execute_sp_executesql("SELECT 1".to_string(), Vec::new(), short())
                    .await?;
                drain_results(client).await
            }
            (Self::StreamedSpExecuteSql, ErrorExit::FailureBeforeTheSend) => client
                .begin_sp_executesql(
                    "SELECT 1 WHERE @v IS NOT NULL".to_string(),
                    vec![streamed()],
                    short(),
                )
                .await
                .map(|_| ()),
            (Self::StoredProcedure, ErrorExit::FailureBeforeTheSend) => {
                client
                    .execute_stored_procedure("dbo.p".to_string(), None, None, short())
                    .await?;
                drain_results(client).await
            }
            (Self::Prepared, ErrorExit::FailureBeforeTheSend) => {
                let mut statement = PreparedStatement::new("SELECT 1");
                client
                    .execute_prepared(&mut statement, Vec::new(), &mut orphaned, short())
                    .await?;
                drain_results(client).await
            }
            (Self::CursorOpen, ErrorExit::FailureBeforeTheSend) => client
                .cursor_open("SELECT 2", scroll, concurrency, 0, Some(1), None)
                .await
                .map(|_| ()),
            (Self::CursorFetch, ErrorExit::FailureBeforeTheSend) => client
                .cursor_fetch(1, FetchDirection::NEXT, 0, 1, Some(1), None)
                .await
                .map(|_| ()),
            (Self::CursorClose, ErrorExit::FailureBeforeTheSend) => {
                client.cursor_close(1, Some(1), None).await
            }
            (Self::BulkCopy, ErrorExit::FailureBeforeTheSend) => bulk_copy(client, internal)
                .timeout(Duration::from_secs(1))
                .write_to_server_zerocopy(one_row())
                .await
                .map(|_| ()),
            (Self::TestUtilPrepare, ErrorExit::FailureBeforeTheSend) => client
                .execute_sp_prepare_for_test("SELECT 2".to_string(), Vec::new(), short())
                .await
                .map(|_| ()),
            // "SLOW" statements are answered after three seconds; a timed-out or
            // cancelled call sends ATTENTION, and a dropped one just goes away.
            (
                Self::Execute,
                ErrorExit::ResponseTimeout
                | ErrorExit::Cancelled
                | ErrorExit::DroppedBeforeTheSend
                | ErrorExit::DroppedAwaitingTheResponse,
            ) => {
                let options = match exit {
                    ErrorExit::ResponseTimeout => short(),
                    ErrorExit::Cancelled => cancelled_soon(),
                    _ => ExecuteOptions::default(),
                };
                client.execute("SELECT SLOW".to_string(), options).await?;
                drain_results(client).await
            }
            (
                Self::SpExecuteSql,
                ErrorExit::ResponseTimeout
                | ErrorExit::Cancelled
                | ErrorExit::DroppedBeforeTheSend
                | ErrorExit::DroppedAwaitingTheResponse,
            ) => {
                let options = match exit {
                    ErrorExit::ResponseTimeout => short(),
                    ErrorExit::Cancelled => cancelled_soon(),
                    _ => ExecuteOptions::default(),
                };
                client
                    .execute_sp_executesql("SELECT SLOW".to_string(), Vec::new(), options)
                    .await?;
                drain_results(client).await
            }
            (Self::StoredProcedure, ErrorExit::ResponseTimeout) => {
                client
                    .execute_stored_procedure("DBO.SLOW".to_string(), None, None, short())
                    .await?;
                drain_results(client).await
            }
            (Self::Prepared, ErrorExit::ResponseTimeout) => {
                let mut statement = PreparedStatement::new("SELECT SLOW");
                client
                    .execute_prepared(&mut statement, Vec::new(), &mut orphaned, short())
                    .await?;
                drain_results(client).await
            }
            (
                Self::CursorOpen,
                ErrorExit::ResponseTimeout
                | ErrorExit::Cancelled
                | ErrorExit::DroppedBeforeTheSend
                | ErrorExit::DroppedAwaitingTheResponse,
            ) => {
                let timeout = (exit == ErrorExit::ResponseTimeout).then_some(1);
                let handle = (exit == ErrorExit::Cancelled).then(|| cancel_soon.child_handle());
                client
                    .cursor_open(
                        "SELECT SLOW",
                        scroll,
                        concurrency,
                        0,
                        timeout,
                        handle.as_ref(),
                    )
                    .await
                    .map(|_| ())
            }
            (Self::BulkCopy, ErrorExit::DroppedBeforeTheSend) => bulk_copy(client, internal)
                .write_to_server_zerocopy(one_row())
                .await
                .map(|_| ()),
            (entry_point, exit) => panic!("no {exit:?} exit is driven for {entry_point:?}"),
        }
    }
}

/// Runs one row of [`ERROR_EXITS`] on a connection of its own and returns what
/// went wrong, if anything: the call must fail through its exit, give the
/// primary's session back by the time it returns, and leave the connection
/// usable.
async fn primary_error_exit(entry_point: SendEntryPoint, exit: ErrorExit) -> Option<String> {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let fail = || {
            QueryResponse::error_only(mssql_mock_tds::TerminalError::new(
                50000,
                16,
                "failed on purpose",
            ))
        };
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows_response("v", &[1]));
        reg.register("SELECT 2", int_rows_response("v", &[]));
        reg.register("SELECT FAIL", fail());
        // Answers the environment resync that a session settled with its
        // response unread calls for.
        reg.register(ENV_PROBE, env_probe_response("master", "us_english"));
        reg.register("SELECT FAIL WHERE @v IS NOT NULL", fail());
        reg.register("DBO.FAIL", fail());
        reg.register("SET TRANSACTION ISOLATION LEVEL READ COMMITTED", fail());
        reg.register_result_sets(
            "SELECT 1; SELECT FAIL",
            vec![
                mssql_mock_tds::ResultSetResponse::new(int_rows_response("a", &[1]), Vec::new()),
                mssql_mock_tds::ResultSetResponse::new(fail(), Vec::new()),
            ],
        );
        if exit == ErrorExit::RejectedPreamble {
            reg.register("INSERT BULK [dbo].[t] ([id] int)", fail());
        }
        reg.register(
            "SELECT SLOW",
            int_rows_response("v", &[1]).with_delay(Duration::from_secs(3)),
        );
        reg.register(
            "DBO.SLOW",
            int_rows_response("v", &[1]).with_delay(Duration::from_secs(3)),
        );
        if exit.holds_the_transaction_lock() {
            reg.register(
                mssql_mock_tds::TM_BEGIN_DELAY_KEY,
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(3)),
            );
        }
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let holder = if exit.holds_the_transaction_lock() {
        let mut holder = client.create_request().unwrap();
        let begin = tokio::spawn(async move {
            holder
                .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .map(|()| holder)
        });
        wait_for_smp_details(&store, |smp| {
            smp.tds_packets.iter().any(|p| p.packet_type == 0x0E)
        })
        .await;
        Some(begin)
    } else {
        None
    };
    let admitted_before = client.requests_admitted();
    let call = entry_point.fail_through(exit, &mut client, &store);
    let outcome = match exit {
        // Dropped once the server has its request, which it answers 3 s later.
        ErrorExit::DroppedAwaitingTheResponse => drop_once_received(&store, call).await,
        // Dropped where it first waits, before its send: for the transaction
        // lock that a request's BEGIN holds for 3 s.
        ErrorExit::DroppedBeforeTheSend => {
            use futures::FutureExt;
            call.now_or_never()
        }
        _ => tokio::time::timeout(Duration::from_secs(10), call)
            .await
            .ok(),
    };
    if outcome.is_none() && !exit.drops_the_call() {
        return Some(format!("{entry_point:?}, {exit:?}: did not return"));
    }
    // Only a call admitted before it was dropped had a session to give back.
    if exit == ErrorExit::DroppedBeforeTheSend && client.requests_admitted() == admitted_before {
        return Some(format!(
            "{entry_point:?}, {exit:?}: dropped before its admission"
        ));
    }
    // The lock holder's BEGIN ends and gives its session back, so a session
    // still active belongs to the primary. Nothing in between releases it.
    let holder = match holder {
        Some(begin) => Some(begin.await.unwrap().expect("the lock holder's BEGIN")),
        None => None,
    };
    // A call dropped while the server still runs its request gets the session
    // back only once that request is cancelled: the settlement sends ATTENTION
    // and caches the session at its acknowledgement (`MS-TDS 2.2.1.7`), in the
    // background, with no further call on the client.
    if exit == ErrorExit::DroppedAwaitingTheResponse {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while client.active_mars_request_count() != 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let attentions = request_count(&store, 0x06).await;
    let seen = (
        match &outcome {
            None => exit.drops_the_call(),
            Some(Err(error)) => exit.failed_this_way(error),
            Some(Ok(())) => false,
        },
        client.active_mars_request_count(),
        client.is_connection_dead(),
    );
    let next = async {
        client.execute("SELECT 1".to_string(), ()).await?;
        drain_results(&mut client).await
    }
    .await;
    drop(holder);
    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let exit_taken = (attentions > 0) == exit.cancels_a_sent_request();
    let objections = mock_objections(&store).await;
    (seen != (true, 0, false) || !exit_taken || next.is_err() || !objections.is_empty()).then(
        || {
            format!(
                "{entry_point:?}, {exit:?}: (failed through the exit, active, dead) = {seen:?} \
             after {outcome:?}, {attentions} ATTENTION; next command: {next:?}; \
             the server recorded {objections:?}"
            )
        },
    )
}

/// The error-exit column of [`mock_mars_idle_primary_admits_every_send_entry_point`]:
/// a primary call that fails once it was admitted gives its session back by the
/// time it returns, as one that succeeds does, through a server error read to the
/// response's final DONE, a rejected `INSERT BULK` preamble, a completed
/// withdrawal, a failure before it sent anything, a response timeout or a
/// cancellation, and when its future is dropped before it sends. Dropped while
/// the server still runs its request, it gets the session back once the request
/// is cancelled, without another call on the client. Otherwise its admission
/// outlives the call, and a request's internal-transaction bulk copy is refused
/// as non-exclusive until the primary's next command.
#[tokio::test]
async fn mock_mars_primary_gives_its_session_back_on_every_error_exit() {
    // Each row's future is large; boxed one at a time, the rows never sit on the stack together.
    let failures: Vec<String> = futures::future::join_all(
        ERROR_EXITS
            .iter()
            .map(|&(entry_point, exit)| Box::pin(primary_error_exit(entry_point, exit))),
    )
    .await
    .into_iter()
    .flatten()
    .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The ways a [`TdsRequest`](mssql_tds::connection::mars::TdsRequest) call can
/// end its command, for the request column of the exit matrix: a command, a read
/// that continues one, and a streamed write.
#[derive(Debug, Clone, Copy)]
enum RequestEntryPoint {
    Execute,
    SpExecuteSql,
    /// `advance_to_rows` reaching a later statement's error.
    AdvanceToRows,
    /// `advance` reaching a later statement's error.
    Advance,
    StreamedSpExecuteSql,
}

const REQUEST_EXITS: [(RequestEntryPoint, ErrorExit); 12] = [
    (
        RequestEntryPoint::Execute,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        RequestEntryPoint::SpExecuteSql,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        RequestEntryPoint::AdvanceToRows,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        RequestEntryPoint::Advance,
        ErrorExit::ServerErrorAfterFinalDone,
    ),
    (
        RequestEntryPoint::StreamedSpExecuteSql,
        ErrorExit::CompletedWithdrawal,
    ),
    (RequestEntryPoint::Execute, ErrorExit::FailureBeforeTheSend),
    (RequestEntryPoint::Execute, ErrorExit::ResponseTimeout),
    (RequestEntryPoint::Execute, ErrorExit::Cancelled),
    (RequestEntryPoint::Execute, ErrorExit::DroppedBeforeTheSend),
    (
        RequestEntryPoint::StreamedSpExecuteSql,
        ErrorExit::DroppedBeforeTheSend,
    ),
    (
        RequestEntryPoint::Execute,
        ErrorExit::DroppedAwaitingTheResponse,
    ),
    (
        RequestEntryPoint::SpExecuteSql,
        ErrorExit::DroppedAwaitingTheResponse,
    ),
];

async fn drain_request(
    request: &mut mssql_tds::connection::mars::TdsRequest,
) -> mssql_tds::core::TdsResult<()> {
    loop {
        while request.next_row().await?.is_some() {}
        if !request.advance_to_rows().await? {
            return Ok(());
        }
    }
}

impl RequestEntryPoint {
    async fn fail_through(
        self,
        exit: ErrorExit,
        request: &mut mssql_tds::connection::mars::TdsRequest,
        store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    ) -> mssql_tds::core::TdsResult<()> {
        use mssql_tds::connection::tds_client::StreamedParamStatus;
        use mssql_tds::message::parameters::rpc_parameters::{
            RpcParameter, StatusFlags, StreamedSqlType,
        };
        let mut cancel = CancelHandle::new();
        // A configured budget is what lets a cancelled write withdraw the request.
        cancel.set_cancel_timeout_secs(5);
        // Fires while the call waits for its "SLOW" response.
        let cancel_soon = if exit == ErrorExit::Cancelled {
            cancel_once_received(store).await
        } else {
            CancelHandle::new()
        };
        let options = match exit {
            // Shorter than the BEGIN holding the transaction lock, and than a "SLOW" response.
            ErrorExit::FailureBeforeTheSend | ErrorExit::ResponseTimeout => ExecuteOptions {
                timeout: Some(1),
                ..Default::default()
            },
            ErrorExit::Cancelled => ExecuteOptions {
                cancel: Some(&cancel_soon),
                ..Default::default()
            },
            ErrorExit::CompletedWithdrawal => ExecuteOptions {
                cancel: Some(&cancel),
                ..Default::default()
            },
            _ => ExecuteOptions::default(),
        };
        let sql = match (self, exit) {
            // The error ends the batch's second result, which the read path reaches.
            (Self::AdvanceToRows | Self::Advance, _) => "SELECT 1; SELECT FAIL",
            (_, ErrorExit::ServerErrorAfterFinalDone) => "SELECT FAIL",
            (
                _,
                ErrorExit::ResponseTimeout
                | ErrorExit::Cancelled
                | ErrorExit::DroppedAwaitingTheResponse,
            ) => "SELECT SLOW",
            _ => "SELECT 1",
        };
        match self {
            Self::Execute | Self::AdvanceToRows => {
                request.execute(sql.to_string(), options).await?;
                drain_request(request).await
            }
            Self::Advance => {
                request.execute(sql.to_string(), options).await?;
                while request.next_row().await?.is_some() {}
                loop {
                    if request.advance().await? == StatementResult::End {
                        return Ok(());
                    }
                }
            }
            Self::SpExecuteSql => {
                request
                    .execute_sp_executesql(sql.to_string(), Vec::new(), options)
                    .await?;
                drain_request(request).await
            }
            Self::StreamedSpExecuteSql => {
                let streamed = RpcParameter::data_at_exec(
                    Some("@v".to_string()),
                    StatusFlags::NONE,
                    StreamedSqlType::NVarcharMax,
                );
                let status = request
                    .begin_sp_executesql(
                        "SELECT 1 WHERE @v IS NOT NULL".to_string(),
                        vec![streamed],
                        options,
                    )
                    .await?;
                assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
                // More than a packet of the value is on the wire when the write is cancelled.
                request.write_streamed_chunk(&[0x41; 20_000]).await?;
                cancel.cancel();
                request.write_streamed_chunk(&[0x41, 0x00]).await
            }
        }
    }
}

/// Runs one row of [`REQUEST_EXITS`], as [`primary_error_exit`] does for the
/// primary: the request's call must fail through its exit, give the session
/// back by the time it returns (once the request is cancelled, when it was
/// dropped while the server ran it) without another call on the request, and
/// leave the request usable: a read after a dropped call reports the
/// interruption, and the next command runs.
async fn request_error_exit(entry_point: RequestEntryPoint, exit: ErrorExit) -> Option<String> {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let fail = || {
            QueryResponse::error_only(mssql_mock_tds::TerminalError::new(
                50000,
                16,
                "failed on purpose",
            ))
        };
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows_response("v", &[1]));
        reg.register("SELECT FAIL", fail());
        // Answers the environment resync that a session settled with its
        // response unread calls for.
        reg.register(ENV_PROBE, env_probe_response("master", "us_english"));
        reg.register_result_sets(
            "SELECT 1; SELECT FAIL",
            vec![
                mssql_mock_tds::ResultSetResponse::new(int_rows_response("a", &[1]), Vec::new()),
                mssql_mock_tds::ResultSetResponse::new(fail(), Vec::new()),
            ],
        );
        reg.register(
            "SELECT SLOW",
            int_rows_response("v", &[1]).with_delay(Duration::from_secs(3)),
        );
        if exit.holds_the_transaction_lock() {
            reg.register(
                mssql_mock_tds::TM_BEGIN_DELAY_KEY,
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(3)),
            );
        }
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let holder = if exit.holds_the_transaction_lock() {
        let mut holder = client.create_request().unwrap();
        let begin = tokio::spawn(async move {
            holder
                .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .map(|()| holder)
        });
        wait_for_smp_details(&store, |smp| {
            smp.tds_packets.iter().any(|p| p.packet_type == 0x0E)
        })
        .await;
        Some(begin)
    } else {
        None
    };
    let mut request = client.create_request().unwrap();
    let call = entry_point.fail_through(exit, &mut request, &store);
    let outcome = match exit {
        // Dropped once the server has its request, which it answers 3 s later.
        ErrorExit::DroppedAwaitingTheResponse => drop_once_received(&store, call).await,
        // Dropped once admitted beside the lock holder, while it waits for the
        // transaction lock that the holder's BEGIN holds for 3 s.
        ErrorExit::DroppedBeforeTheSend => drop_once_active(&client, 2, call).await,
        _ => tokio::time::timeout(Duration::from_secs(10), call)
            .await
            .ok(),
    };
    if outcome.is_none() && !exit.drops_the_call() {
        return Some(format!("{entry_point:?}, {exit:?}: did not return"));
    }
    // The lock holder's BEGIN ends and gives its session back, so a session
    // still active belongs to the request. Nothing in between releases it.
    let holder = match holder {
        Some(begin) => Some(begin.await.unwrap().expect("the lock holder's BEGIN")),
        None => None,
    };
    if exit == ErrorExit::DroppedAwaitingTheResponse {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while client.active_mars_request_count() != 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let attentions = request_count(&store, 0x06).await;
    let seen = (
        match &outcome {
            None => exit.drops_the_call(),
            Some(Err(error)) => exit.failed_this_way(error),
            Some(Ok(())) => false,
        },
        client.active_mars_request_count(),
        client.is_connection_dead(),
    );
    let exit_taken = (attentions > 0) == exit.cancels_a_sent_request();
    let reported = !exit.drops_the_call()
        || matches!(request.advance_to_rows().await, Err(Error::UsageError(_)));
    let next = async {
        request.execute("SELECT 1".to_string(), ()).await?;
        drain_request(&mut request).await
    }
    .await;
    drop(request);
    drop(holder);
    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    (seen != (true, 0, false)
        || !exit_taken
        || !reported
        || next.is_err()
        || !objections.is_empty())
    .then(|| {
        format!(
            "{entry_point:?}, {exit:?}: (failed through the exit, active, dead) = {seen:?} \
             after {outcome:?}, {attentions} ATTENTION, interruption reported: {reported}; \
             next command: {next:?}; the server recorded {objections:?}"
        )
    })
}

/// The request column of the exit matrix: a `TdsRequest` call that fails once
/// its command was admitted gives the session back by the time it returns, on
/// every exit, as a primary call does
/// ([`mock_mars_primary_gives_its_session_back_on_every_error_exit`]), and so
/// does one whose future is dropped. Otherwise the request keeps its admission
/// until its next call or its drop, and a sibling's internal-transaction bulk
/// copy is refused as non-exclusive meanwhile.
#[tokio::test]
async fn mock_mars_request_gives_its_session_back_on_every_error_exit() {
    let failures: Vec<String> = futures::future::join_all(
        REQUEST_EXITS
            .iter()
            .map(|&(entry_point, exit)| Box::pin(request_error_exit(entry_point, exit))),
    )
    .await
    .into_iter()
    .flatten()
    .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A command sent by each path that waits for the transaction lock.
#[derive(Debug, Clone, Copy)]
enum LockedCommand {
    Batch,
    SpExecuteSql,
    StoredProcedure,
    PreparedBatch,
}

/// Runs `command` on the primary client with a two-second timeout while a
/// request's BEGIN holds the transaction lock for one second; the command's
/// response arrives `response_delay` after its request. Returns the command's
/// outcome and how long it took.
async fn command_behind_a_transaction_request(
    command: LockedCommand,
    response_delay: Duration,
) -> (mssql_tds::core::TdsResult<()>, Duration) {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT LOCKED",
            int_rows_response("v", &[1]).with_delay(response_delay),
        );
        reg.register(
            mssql_mock_tds::RPC_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(response_delay),
        );
        reg.register(
            mssql_mock_tds::TM_BEGIN_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(1)),
        );
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut statement = mssql_tds::connection::tds_client::PreparedStatement::new("SELECT LOCKED");
    let mut orphaned = None;
    if matches!(command, LockedCommand::PreparedBatch) {
        client
            .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
            .await
            .unwrap();
        drain_results(&mut client).await.unwrap();
    }
    let mut holder = client.create_request().unwrap();
    let begin = tokio::spawn(async move {
        holder
            .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
            .await
    });
    wait_for_smp_details(&store, |smp| {
        smp.tds_packets.iter().any(|p| p.packet_type == 0x0E)
    })
    .await;

    let options = ExecuteOptions {
        timeout: Some(2),
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let outcome = match command {
        LockedCommand::Batch => client
            .execute("SELECT LOCKED".to_string(), options)
            .await
            .map(|_| ()),
        LockedCommand::SpExecuteSql => client
            .execute_sp_executesql("SELECT LOCKED".to_string(), Vec::new(), options)
            .await
            .map(|_| ()),
        LockedCommand::StoredProcedure => client
            .execute_stored_procedure("dbo.locked".to_string(), None, None, options)
            .await
            .map(|_| ()),
        LockedCommand::PreparedBatch => client
            .execute_prepared_batch(
                &mut statement,
                vec![Ok((0, Vec::new()))],
                &mut orphaned,
                options,
            )
            .await
            .map(|_| ()),
    };
    let took = started.elapsed();
    let _ = client.close_query().await;
    begin.await.unwrap().unwrap();
    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    assert!(
        objections.is_empty(),
        "{command:?}, response after {response_delay:?}: {objections:?}"
    );
    (outcome, took)
}

/// A request that waits for the transaction lock, held by a transaction manager
/// request on another session, waits within its command timeout, and the wait
/// counts against its response's budget too: the command ends within its
/// timeout whichever path sends it, rather than waiting its full timeout again
/// for the response. A response that arrives within what is left is read, so
/// the paths that measure their send themselves (the batch, the prepared batch)
/// are not charged twice.
#[tokio::test]
async fn mock_mars_transaction_lock_wait_counts_against_the_response_timeout() {
    let fits = Duration::from_millis(400);
    let overruns = Duration::from_millis(1400);
    let rows = [
        (LockedCommand::Batch, fits),
        (LockedCommand::Batch, overruns),
        (LockedCommand::SpExecuteSql, fits),
        (LockedCommand::SpExecuteSql, overruns),
        (LockedCommand::StoredProcedure, fits),
        (LockedCommand::StoredProcedure, overruns),
        (LockedCommand::PreparedBatch, fits),
        (LockedCommand::PreparedBatch, overruns),
    ];
    let outcomes = futures::future::join_all(
        rows.map(|(command, delay)| command_behind_a_transaction_request(command, delay)),
    )
    .await;
    let mut failures = Vec::new();
    for ((command, delay), (outcome, took)) in rows.into_iter().zip(outcomes) {
        let timed_out = matches!(outcome, Err(Error::TimeoutError(_)));
        let expected = delay == overruns;
        if timed_out != expected || (!timed_out && outcome.is_err()) {
            failures.push(format!(
                "{command:?}, response after {delay:?}: {outcome:?} after {took:?}"
            ));
        }
        if took < Duration::from_millis(900) {
            failures.push(format!(
                "{command:?}, response after {delay:?}: did not wait for the BEGIN ({took:?})"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// What a primary bulk copy's MARS admission waits for before it can send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdmissionWait {
    /// A request carrying an armed connection reset holds the admission gate
    /// until the server acknowledges the reset with its response.
    ResetCarrier,
    /// The connection's environment is uncertain, so the copy, admitted alone,
    /// asks the server for it first.
    EnvironmentResync,
}

/// The request of a primary bulk copy whose admission waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyRequest {
    /// The bulk load, with the destination's metadata already known.
    BulkLoad,
    /// The destination metadata query the copy sends first. The mock answers
    /// it with a bare DONE, so a copy whose query is sent fails without
    /// timing out.
    MetadataQuery,
}

/// Runs a primary bulk copy with `left` of its 30 s timeout, started earlier
/// with `BulkCopy::start_timeout_at`, while the admission of its `request`
/// waits `delay` for `wait`; returns how the copy ended, how long it took and
/// how many requests were still active when it returned.
async fn bulk_copy_admitted_after(
    wait: AdmissionWait,
    request: CopyRequest,
    delay: Duration,
    left: Duration,
) -> (mssql_tds::core::TdsResult<()>, Duration, usize) {
    use mssql_tds::connection::bulk_copy::BulkCopy;

    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT CARRY",
            int_rows_response("v", &[1]).with_delay(delay),
        );
        reg.register(
            "SELECT SLOW",
            int_rows_response("v", &[1]).with_delay(Duration::from_secs(3)),
        );
        reg.register(
            ENV_PROBE,
            env_probe_response("master", "us_english").with_delay(delay),
        );
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let carried = match wait {
        AdmissionWait::ResetCarrier => {
            client.try_prepare_reset_connection(false).unwrap();
            let mut carrier = client.create_request().unwrap();
            let carried = tokio::spawn(async move {
                carrier.execute("SELECT CARRY".to_string(), ()).await?;
                drain_request(&mut carrier).await
            });
            // The carrier's request reached the server with the reset bit
            // (`MS-TDS 2.2.3.1.2`), so admissions now wait for its acknowledgement.
            wait_for_smp_details(&store, |smp| !reset_bits(smp).is_empty()).await;
            Some(carried)
        }
        AdmissionWait::EnvironmentResync => {
            // A request dropped while the server runs it leaves its response
            // unread, and with it the environment the batch may have changed.
            let mut dropped = client.create_request().unwrap();
            let _ =
                drop_once_received(&store, dropped.execute("SELECT SLOW".to_string(), ())).await;
            drop(dropped);
            let settled = tokio::time::Instant::now() + Duration::from_secs(5);
            while client.active_mars_request_count() != 0 && tokio::time::Instant::now() < settled {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                !client.is_environment_known(),
                "the dropped request left the environment uncertain"
            );
            None
        }
    };

    let timeout = Duration::from_secs(30);
    let mut bulk = BulkCopy::new(&mut client, "dbo.t").timeout(timeout);
    if request == CopyRequest::BulkLoad {
        bulk = bulk.with_destination_metadata_for_test(int_destination());
    }
    bulk.start_timeout_at(
        std::time::Instant::now()
            .checked_sub(timeout - left)
            .expect("an instant before the copy's timeout started"),
    );
    let started = std::time::Instant::now();
    let outcome = bulk
        .write_to_server_zerocopy([GatedIntRow {
            value: 1,
            gate: None,
        }])
        .await
        .map(|_| ());
    let took = started.elapsed();
    drop(bulk);
    let active = client.active_mars_request_count();
    if let Some(carried) = carried {
        carried
            .await
            .unwrap()
            .expect("the carrier's command completes");
    }
    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    assert!(
        objections.is_empty(),
        "{wait:?} {request:?}, {delay:?} wait with {left:?} left: {objections:?}"
    );
    (outcome, took, active)
}

/// A primary bulk copy's operation deadline bounds its MARS admissions, as its
/// command timeout does: the wait behind a request carrying a connection reset
/// and the environment resync an admission runs. A copy with 1.1 s of its 30 s
/// left times out when that time runs out, not after the 4 s it waits for, a
/// fresh 30 s or the whole seconds of the resync's own timeout. The metadata
/// query it sends first is bounded by its own timeout, set to what is left in
/// whole seconds. A copy whose wait fits what is left goes on, so the wait is
/// charged once. A resync cut by the deadline is cancelled and settled before
/// the copy returns, as a command's own timeout is, so nothing is left active.
#[tokio::test]
async fn mock_mars_bulk_copy_deadline_bounds_its_admission_waits() {
    // 1.1 s, so a probe bounded only by its whole-second timeout (2 s) overruns too.
    let overrun = (Duration::from_secs(4), Duration::from_millis(1100));
    let fits = (Duration::from_millis(1200), Duration::from_secs(2));
    let rows = [
        (AdmissionWait::ResetCarrier, CopyRequest::BulkLoad, overrun),
        (AdmissionWait::ResetCarrier, CopyRequest::BulkLoad, fits),
        (
            AdmissionWait::EnvironmentResync,
            CopyRequest::BulkLoad,
            overrun,
        ),
        (
            AdmissionWait::EnvironmentResync,
            CopyRequest::BulkLoad,
            fits,
        ),
        (
            AdmissionWait::ResetCarrier,
            CopyRequest::MetadataQuery,
            overrun,
        ),
        (
            AdmissionWait::ResetCarrier,
            CopyRequest::MetadataQuery,
            fits,
        ),
    ];
    let outcomes = futures::future::join_all(rows.iter().map(|&(wait, request, (delay, left))| {
        Box::pin(bulk_copy_admitted_after(wait, request, delay, left))
    }))
    .await;
    let mut failures = Vec::new();
    for ((wait, request, (delay, left)), (outcome, took, active)) in rows.into_iter().zip(outcomes)
    {
        let timed_out = matches!(outcome, Err(Error::TimeoutError(_)));
        // The metadata query's own timeout counts whole seconds.
        let slack = match request {
            CopyRequest::BulkLoad => Duration::from_millis(500),
            CopyRequest::MetadataQuery => Duration::from_millis(1500),
        };
        let ok = if (delay, left) == overrun {
            timed_out && took >= left - Duration::from_millis(100) && took < left + slack
        } else {
            let went_on = match request {
                CopyRequest::BulkLoad => outcome.is_ok(),
                CopyRequest::MetadataQuery => outcome.is_err() && !timed_out,
            };
            went_on && took >= delay - Duration::from_millis(100)
        };
        // A reset carrier may still run; nothing else may.
        let settled = wait == AdmissionWait::ResetCarrier || active == 0;
        if !ok || !settled {
            failures.push(format!(
                "{wait:?} {request:?}, {delay:?} wait with {left:?} left: {outcome:?} after {took:?}, {active} active"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// `[dbo].[t]`'s destination metadata batch, as `mssql-tds` builds it
/// (`metadata_retriever.rs`, `build_table_metadata_query`).
const DBO_T_METADATA_QUERY: &str = r#"SELECT @@TRANCOUNT;

DECLARE @Column_Names NVARCHAR(MAX) = NULL;
DECLARE @object_id INT = OBJECT_ID(N'[dbo].[t]');
DECLARE @sql NVARCHAR(MAX);
SET @sql = N'SELECT @CN = COALESCE(@CN + N'', '', N'''') + QUOTENAME([name]) FROM sys.all_columns WHERE [object_id] = @ObjId';
IF EXISTS (SELECT TOP 1 * FROM sys.all_columns WHERE [object_id] = OBJECT_ID('sys.all_columns') AND [name] = 'graph_type')
    SET @sql = @sql + N' AND COALESCE([graph_type], 0) NOT IN (1, 3, 4, 6, 7)';
SET @sql = @sql + N' ORDER BY [column_id] ASC';
EXEC sp_executesql @sql, N'@CN NVARCHAR(MAX) OUTPUT, @ObjId INT', @CN = @Column_Names OUTPUT, @ObjId = @object_id;

SELECT @Column_Names = COALESCE(@Column_Names, '*');

SET FMTONLY ON;
EXEC(N'SELECT ' + @Column_Names + N' FROM [dbo].[t]');
SET FMTONLY OFF;

EXEC sp_tablecollations_100 N'[dbo].[t]';"#;

/// When a bulk copy on a MARS request's session starts its timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyClock {
    /// `start_timeout_at` an instant taken before the session is acquired, so
    /// the timeout counts the admission, as `mssql-py-core` starts it.
    BeforeAdmission,
    /// `start_timeout` once the session is acquired.
    AfterAdmission,
    /// Not started early: the timeout starts when writing begins.
    AtWrite,
}

/// How a bulk copy sends its destination metadata query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetadataLookup {
    /// Inside `write_to_server_zerocopy`.
    InWrite,
    /// `retrieve_destination_metadata` first, as `mssql-py-core` calls it.
    First,
}

/// Bulk copies one row into `dbo.t` with a `timeout_secs` timeout started per
/// `clock`, on the session of a MARS request admitted about 1.5 s late, behind
/// a request carrying a connection reset. The server answers the metadata query
/// after `metadata_delay`. Returns how the copy ended, how long the admission
/// took, and how long the copy took from the instant its timeout counts from
/// (for `AtWrite`, its first call).
async fn request_bulk_copy_admitted_late(
    clock: CopyClock,
    lookup: MetadataLookup,
    timeout_secs: u64,
    metadata_delay: Duration,
) -> (mssql_tds::core::TdsResult<()>, Duration, Duration) {
    use mssql_mock_tds::ResultSetResponse;
    use mssql_tds::connection::bulk_copy::BulkCopy;

    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT CARRY",
            int_rows_response("v", &[1]).with_delay(Duration::from_millis(1500)),
        );
        // `@@TRANCOUNT` 0, then the one `INT` column `id`, which has no collation.
        reg.register_result_sets(
            DBO_T_METADATA_QUERY,
            vec![
                ResultSetResponse::new(
                    int_rows_response("", &[0]).with_delay(metadata_delay),
                    Vec::new(),
                ),
                ResultSetResponse::new(int_rows_response("id", &[]), Vec::new()),
                ResultSetResponse::new(int_rows_response("colid", &[]), Vec::new()),
            ],
        );
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    client.try_prepare_reset_connection(false).unwrap();
    let mut carrier = client.create_request().unwrap();
    let carried = tokio::spawn(async move {
        carrier.execute("SELECT CARRY".to_string(), ()).await?;
        drain_request(&mut carrier).await
    });
    // The carrier's request reached the server with the reset bit
    // (`MS-TDS 2.2.3.1.2`), so admissions now wait for its acknowledgement.
    wait_for_smp_details(&store, |smp| !reset_bits(smp).is_empty()).await;

    let timeout = Duration::from_secs(timeout_secs);
    let mut request = client.create_request().unwrap();
    let before = std::time::Instant::now();
    let session = request
        .acquire_session_mut(true, Some(30), None)
        .await
        .expect("admitted once the reset is acknowledged");
    let admission = before.elapsed();
    let mut bulk = BulkCopy::new(session, "dbo.t").timeout(timeout);
    let counted_from = match clock {
        CopyClock::BeforeAdmission => {
            bulk.start_timeout_at(before);
            before
        }
        CopyClock::AfterAdmission => {
            bulk.start_timeout();
            std::time::Instant::now()
        }
        CopyClock::AtWrite => std::time::Instant::now(),
    };
    let first = match lookup {
        MetadataLookup::First => bulk.retrieve_destination_metadata().await.map(drop),
        MetadataLookup::InWrite => Ok(()),
    };
    let outcome = match first {
        Ok(()) => bulk
            .write_to_server_zerocopy([GatedIntRow {
                value: 1,
                gate: None,
            }])
            .await
            .map(drop),
        Err(error) => Err(error),
    };
    let took = counted_from.elapsed();
    drop(bulk);
    drop(request);
    carried
        .await
        .unwrap()
        .expect("the carrier's command completes");
    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    assert!(
        objections.is_empty(),
        "{clock:?} {lookup:?}, {timeout_secs} s timeout: {objections:?}"
    );
    (outcome, admission, took)
}

/// A bulk copy on a MARS request's session whose timeout started takes the
/// budget of its requests from that timeout alone, as a primary bulk copy does.
/// The session's admission, which the timeout counts when it started before the
/// session was acquired, is not charged to the metadata query again:
/// - with 3 s from before an admission of about 1.5 s, a query the server
///   answers late lasts until the copy's deadline, in whole seconds rounded up,
///   not 1 s less, whether `write_to_server_zerocopy` sends it or
///   `retrieve_destination_metadata` does;
/// - with 2 s, the copy goes on, where a second charge of the admission would
///   leave the query no time at all;
/// - with 3 s started once the session is acquired, the query lasts the 3 s.
///
/// A copy whose timeout starts when writing begins does not count the
/// admission, which is charged once to its first request, as to any command
/// that follows an admission: its query lasts 3 s less the admission's whole
/// seconds.
#[tokio::test]
async fn mock_mars_request_session_bulk_copy_charges_its_admission_once() {
    use CopyClock::{AfterAdmission, AtWrite, BeforeAdmission};
    use MetadataLookup::{First, InWrite};
    let late = Duration::from_secs(10);
    let rows = [
        (BeforeAdmission, InWrite, 3, late),
        (BeforeAdmission, First, 3, late),
        (BeforeAdmission, InWrite, 2, Duration::ZERO),
        (AfterAdmission, First, 3, late),
        (AtWrite, InWrite, 3, late),
        (AtWrite, First, 3, late),
    ];
    let outcomes = futures::future::join_all(rows.iter().map(|&(clock, lookup, secs, delay)| {
        Box::pin(request_bulk_copy_admitted_late(clock, lookup, secs, delay))
    }))
    .await;
    let mut failures = Vec::new();
    for ((clock, lookup, secs, delay), (outcome, admission, took)) in rows.into_iter().zip(outcomes)
    {
        // The test needs an admission of whole seconds 1 for each charge to show.
        let charged = Duration::from_secs(admission.as_secs());
        if charged != Duration::from_secs(1) {
            failures.push(format!(
                "{clock:?} {lookup:?}: the admission took {admission:?}, not 1 s and a fraction"
            ));
            continue;
        }
        let timeout = Duration::from_secs(secs);
        let ok = if delay.is_zero() {
            outcome.is_ok()
        } else {
            // The lookup ends by its own timeout, a whole number of seconds.
            let lasts = if clock == AtWrite {
                timeout - charged
            } else {
                timeout
            };
            let slack = if clock == AtWrite {
                Duration::from_millis(500)
            } else {
                Duration::from_millis(1500)
            };
            matches!(outcome, Err(Error::TimeoutError(_)))
                && took >= lasts - Duration::from_millis(50)
                && took < lasts + slack
        };
        if !ok {
            failures.push(format!(
                "{clock:?} {lookup:?}, {secs} s timeout, metadata after {delay:?}: \
                 {outcome:?} after {took:?}, admitted after {admission:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A wait a MARS request can meet between its call and its send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChargedWait {
    /// Admission, behind a request carrying a connection reset.
    Admission,
    /// The transaction lock, which a sibling request's BEGIN holds.
    TransactionLock,
}

/// A request crossed with a [`ChargedWait`], and when its clock starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChargedRequest {
    /// A primary command with a 3 s timeout.
    PrimaryCommand,
    /// A `TdsRequest` command with a 3 s timeout.
    RequestCommand,
    /// A primary bulk copy's bulk load, its 3 s timeout started before the wait.
    PrimaryBulkLoadStarted,
    /// A primary bulk copy's bulk load, its 3 s timeout started when writing begins.
    PrimaryBulkLoadAtWrite,
    /// A primary bulk copy's metadata query, its 3 s timeout started before the wait.
    PrimaryMetadataQueryStarted,
    /// A bulk load on a session a request hands out, its 3 s timeout started once
    /// the session is acquired.
    SessionBulkLoadStarted,
    /// A bulk load on a session a request hands out, its 3 s timeout started when
    /// writing begins.
    SessionBulkLoadAtWrite,
}

/// Runs `request` on a MARS connection while it waits about 1.8 s for `wait`
/// before its send, so that a wait charged twice in whole seconds uses up the
/// request's 3 s; the server answers it 10 s late. Returns how it ended and how
/// long it took from the instant its clock counts from.
async fn charged_wait_row(
    wait: ChargedWait,
    request: ChargedRequest,
) -> (mssql_tds::core::TdsResult<()>, Duration) {
    use mssql_mock_tds::ResultSetResponse;
    use mssql_tds::connection::bulk_copy::BulkCopy;

    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let held = Duration::from_millis(1800);
    let late = Duration::from_secs(10);
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT CARRY",
            int_rows_response("v", &[1]).with_delay(held),
        );
        reg.register(
            mssql_mock_tds::TM_BEGIN_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(held),
        );
        reg.register("SELECT LATE", int_rows_response("v", &[1]).with_delay(late));
        reg.register(
            "INSERT BULK [dbo].[t] ([id] int)",
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(late),
        );
        reg.register_result_sets(
            DBO_T_METADATA_QUERY,
            vec![
                ResultSetResponse::new(int_rows_response("", &[0]).with_delay(late), Vec::new()),
                ResultSetResponse::new(int_rows_response("id", &[]), Vec::new()),
                ResultSetResponse::new(int_rows_response("colid", &[]), Vec::new()),
            ],
        );
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let holder = match wait {
        ChargedWait::Admission => {
            client.try_prepare_reset_connection(false).unwrap();
            let mut carrier = client.create_request().unwrap();
            let carried = tokio::spawn(async move {
                carrier.execute("SELECT CARRY".to_string(), ()).await?;
                drain_request(&mut carrier).await
            });
            // The carrier's request reached the server with the reset bit
            // (`MS-TDS 2.2.3.1.2`), so admissions now wait for its acknowledgement.
            wait_for_smp_details(&store, |smp| !reset_bits(smp).is_empty()).await;
            carried
        }
        ChargedWait::TransactionLock => {
            let mut sibling = client.create_request().unwrap();
            let begun = tokio::spawn(async move {
                sibling
                    .begin_transaction_with_options(
                        TransactionIsolationLevel::ReadCommitted,
                        None,
                        (),
                    )
                    .await
            });
            wait_for_smp_details(&store, |smp| {
                smp.tds_packets.iter().any(|p| p.packet_type == 0x0E)
            })
            .await;
            begun
        }
    };
    let timeout = Duration::from_secs(3);
    let row = [GatedIntRow {
        value: 1,
        gate: None,
    }];
    let mut session_request = client.create_request().unwrap();
    let (outcome, took) = match request {
        ChargedRequest::PrimaryCommand => {
            let started = std::time::Instant::now();
            let options = ExecuteOptions {
                timeout: Some(3),
                ..Default::default()
            };
            let outcome = client
                .execute("SELECT LATE".to_string(), options)
                .await
                .map(drop);
            (outcome, started.elapsed())
        }
        ChargedRequest::RequestCommand => {
            let started = std::time::Instant::now();
            let options = ExecuteOptions {
                timeout: Some(3),
                ..Default::default()
            };
            let outcome = session_request
                .execute("SELECT LATE".to_string(), options)
                .await
                .map(drop);
            (outcome, started.elapsed())
        }
        ChargedRequest::PrimaryBulkLoadStarted
        | ChargedRequest::PrimaryBulkLoadAtWrite
        | ChargedRequest::PrimaryMetadataQueryStarted => {
            let mut bulk = BulkCopy::new(&mut client, "dbo.t").timeout(timeout);
            if request != ChargedRequest::PrimaryMetadataQueryStarted {
                bulk = bulk.with_destination_metadata_for_test(int_destination());
            }
            let started = std::time::Instant::now();
            if request != ChargedRequest::PrimaryBulkLoadAtWrite {
                bulk.start_timeout_at(started);
            }
            let outcome = bulk.write_to_server_zerocopy(row).await.map(drop);
            (outcome, started.elapsed())
        }
        ChargedRequest::SessionBulkLoadStarted | ChargedRequest::SessionBulkLoadAtWrite => {
            let session = session_request
                .acquire_session_mut(true, Some(30), None)
                .await
                .expect("admitted beside the BEGIN");
            let mut bulk = BulkCopy::new(session, "dbo.t")
                .timeout(timeout)
                .with_destination_metadata_for_test(int_destination());
            let started = std::time::Instant::now();
            if request == ChargedRequest::SessionBulkLoadStarted {
                bulk.start_timeout();
            }
            let outcome = bulk.write_to_server_zerocopy(row).await.map(drop);
            (outcome, started.elapsed())
        }
    };
    drop(session_request);
    let _ = holder.await;
    let _ = client.close_connection().await;
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    assert!(
        objections.is_empty(),
        "{wait:?} {request:?}: {objections:?}"
    );
    (outcome, took)
}

/// A wait before a request's send is charged once, to the one deadline the
/// request has, on every path that meets it, however its clock started. An
/// admission is charged in whole seconds, to a primary command, a `TdsRequest`
/// command and a primary bulk copy's bulk load, whose started timeout counts it
/// instead. The transaction lock's wait is charged exactly, on a `TdsRequest`
/// command, a primary bulk copy's bulk load and metadata query, and a bulk load
/// on a session a request hands out. The server answers each request late, so
/// each times out when its budget runs out: 3 s after its clock started, or,
/// for an admission's whole-second charge, 3 s after the admission less its
/// whole seconds. A wait charged twice ends the request a second or more early.
#[tokio::test]
async fn mock_mars_wait_before_a_send_is_charged_once_on_every_path() {
    use ChargedRequest::*;
    let rows = [
        (ChargedWait::Admission, PrimaryCommand),
        (ChargedWait::Admission, RequestCommand),
        (ChargedWait::Admission, PrimaryBulkLoadStarted),
        (ChargedWait::Admission, PrimaryBulkLoadAtWrite),
        (ChargedWait::TransactionLock, RequestCommand),
        (ChargedWait::TransactionLock, PrimaryBulkLoadStarted),
        (ChargedWait::TransactionLock, PrimaryBulkLoadAtWrite),
        (ChargedWait::TransactionLock, PrimaryMetadataQueryStarted),
        (ChargedWait::TransactionLock, SessionBulkLoadStarted),
        (ChargedWait::TransactionLock, SessionBulkLoadAtWrite),
    ];
    let outcomes = futures::future::join_all(
        rows.iter()
            .map(|&(wait, request)| Box::pin(charged_wait_row(wait, request))),
    )
    .await;
    let mut failures = Vec::new();
    for ((wait, request), (outcome, took)) in rows.into_iter().zip(outcomes) {
        // The admission of about 1.8 s is charged in whole seconds, so its
        // request's 3 s run on for the 0.8 s the charge leaves out, unless a
        // started copy's deadline ends them first.
        let lasts = match (wait, request) {
            (ChargedWait::Admission, PrimaryBulkLoadStarted)
            | (ChargedWait::TransactionLock, _) => Duration::from_secs(3),
            (ChargedWait::Admission, _) => Duration::from_millis(3800),
        };
        let ok = matches!(outcome, Err(Error::TimeoutError(_)))
            && took >= lasts - Duration::from_millis(150)
            && took < lasts + Duration::from_millis(500);
        if !ok {
            failures.push(format!(
                "{wait:?} {request:?}: {outcome:?} after {took:?}, expected about {lasts:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
/// still running may copy an older environment back over the answer
/// (spec-ambiguities.md, MS-TDS 2.2.7.9). The environment stays unknown, so
/// bindings keep their caches of it gated, until a request admitted alone asks.
#[tokio::test]
async fn mock_mars_request_beside_a_settling_one_keeps_the_environment_unknown() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT SLOW",
            int_rows_response("v", &[1]).with_delay(Duration::from_secs(3)),
        );
        reg.register("SELECT 9", int_rows_response("v", &[9]));
        reg.register(
            ATTENTION_DELAY_KEY,
            QueryResponse::select_one().with_delay(Duration::from_millis(1500)),
        );
        reg.register(ENV_PROBE, env_probe_response("tempdb", "us_english"));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut dropped = client.create_request().unwrap();
    let interrupted =
        drop_once_received(&store, dropped.execute("SELECT SLOW".to_string(), ())).await;
    assert!(interrupted.is_none(), "the response is delayed");
    // Its ATTENTION's acknowledgement is delayed, so its session still settles.
    assert_eq!(client.active_mars_request_count(), 1);
    assert!(!client.is_environment_known());

    let (mut beside, _) = client
        .execute_request("SELECT 9".to_string(), ())
        .await
        .unwrap();
    assert_eq!(expect_int(&beside.next_row().await.unwrap().unwrap()), 9);
    beside.close_query().await.unwrap();
    drop(beside);
    assert!(
        !client.is_environment_known(),
        "a request admitted beside another leaves the environment unknown"
    );
    assert_eq!(client.current_database(), "master", "no resync ran");

    client.wait_for_mars_idle(Some(5), None).await.unwrap();
    let (mut alone, _) = client
        .execute_request("SELECT 9".to_string(), ())
        .await
        .unwrap();
    assert_eq!(expect_int(&alone.next_row().await.unwrap().unwrap()), 9);
    alone.close_query().await.unwrap();
    drop(alone);
    assert!(
        client.is_environment_known(),
        "a request admitted alone resyncs"
    );
    assert_eq!(client.current_database(), "tempdb");

    drop(dropped);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    assert!(objections.is_empty(), "{objections:?}");
}

/// Calling a transaction-barrier write entry point or a cursor RPC on a handle
/// whose own streamed parameter write is still parked (`NeedData`, holding the
/// `txn_barrier` read guard) must fail at once with `UsageError` rather than
/// deadlocking on the barrier or corrupting the stream. Covers both
/// `TdsRequest` BEGIN entry points (via `begin_sp_executesql` and via
/// `acquire_session_mut` + `begin_execute_prepared`), all four
/// `*_transaction_shared` entry points on both the primary client and a leased
/// session, and cursor RPCs while a streamed write is active. The parked stream
/// still completes cleanly afterwards, and a sibling's `*_transaction_shared`
/// still succeeds once a separate request finishes its stream.
#[tokio::test]
async fn mock_mars_active_streamed_write_rejects_conflicting_transaction_and_cursor_calls() {
    use mssql_tds::connection::cursor_ops::CursorClient;
    use mssql_tds::connection::tds_client::{PreparedStatement, StreamedParamStatus};
    use mssql_tds::cursor::{CursorConcurrency, CursorScrollOption};

    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(STREAMED_CARRIER, int_rows_response("v", &[1]));
        reg.register("SELECT 1", int_rows_response("v", &[1]));
    }
    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let bound = Duration::from_millis(500);
    let mut failures: Vec<String> = Vec::new();
    let mut check_usage =
        |label: &str, outcome: Result<mssql_tds::core::TdsResult<()>, _>| match outcome {
            Ok(Err(Error::UsageError(_))) => {}
            Ok(other) => failures.push(format!("{label}: expected UsageError, got {other:?}")),
            Err(_) => failures.push(format!("{label}: timed out (self-deadlock)")),
        };

    // 1. TdsRequest with an active streamed write via begin_sp_executesql.
    {
        let mut req = client.create_request().unwrap();
        let status = req
            .begin_sp_executesql(STREAMED_CARRIER.to_string(), vec![streamed_value()], ())
            .await
            .unwrap();
        assert!(matches!(status, StreamedParamStatus::NeedData { .. }));

        check_usage(
            "TdsRequest(begin_sp_executesql)::begin_transaction_with_options",
            tokio::time::timeout(
                bound,
                req.begin_transaction_with_options(
                    TransactionIsolationLevel::ReadCommitted,
                    None,
                    (),
                ),
            )
            .await,
        );
        check_usage(
            "TdsRequest(begin_sp_executesql)::begin_transaction_if_none",
            tokio::time::timeout(bound, async {
                req.begin_transaction_if_none(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await
                    .map(drop)
            })
            .await,
        );

        req.write_streamed_chunk(&[0x41, 0x00]).await.unwrap();
        let done = req.end_streamed_param().await.unwrap();
        assert!(matches!(
            done,
            StreamedParamStatus::Complete(StatementResult::Rows)
        ));
        assert_eq!(expect_int(&req.next_row().await.unwrap().unwrap()), 1);
        req.close_query().await.unwrap();
    }

    // 2. TdsRequest with an active streamed write via acquire_session_mut + begin_execute_prepared.
    {
        let mut req = client.create_request().unwrap();
        let mut prepared = PreparedStatement::new(STREAMED_CARRIER.to_string());
        let mut orphaned = None;
        let status = {
            let session = req.acquire_session_mut(true, None, None).await.unwrap();
            session
                .begin_execute_prepared(&mut prepared, vec![streamed_value()], &mut orphaned, ())
                .await
                .unwrap()
        };
        assert!(matches!(status, StreamedParamStatus::NeedData { .. }));

        check_usage(
            "TdsRequest(begin_execute_prepared)::begin_transaction_with_options",
            tokio::time::timeout(
                bound,
                req.begin_transaction_with_options(
                    TransactionIsolationLevel::ReadCommitted,
                    None,
                    (),
                ),
            )
            .await,
        );
        check_usage(
            "TdsRequest(begin_execute_prepared)::begin_transaction_if_none",
            tokio::time::timeout(bound, async {
                req.begin_transaction_if_none(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await
                    .map(drop)
            })
            .await,
        );

        req.write_streamed_chunk(&[0x41, 0x00]).await.unwrap();
        let done = {
            let session = req.acquire_session_mut(true, None, None).await.unwrap();
            session
                .end_execute_prepared_param(&mut prepared, &mut orphaned)
                .await
                .unwrap()
        };
        assert!(matches!(
            done,
            StreamedParamStatus::Complete(StatementResult::Rows)
        ));
        req.close_query().await.unwrap();
    }

    // 3. Primary TdsClient with an active streamed write.
    {
        let status = client
            .begin_sp_executesql(STREAMED_CARRIER.to_string(), vec![streamed_value()], ())
            .await
            .unwrap();
        assert!(matches!(status, StreamedParamStatus::NeedData { .. }));

        check_usage(
            "primary::begin_transaction_shared",
            tokio::time::timeout(
                bound,
                client.begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ()),
            )
            .await,
        );
        check_usage(
            "primary::commit_transaction_shared",
            tokio::time::timeout(bound, client.commit_transaction_shared(None, ())).await,
        );
        check_usage(
            "primary::rollback_transaction_shared",
            tokio::time::timeout(bound, client.rollback_transaction_shared(None, ())).await,
        );
        check_usage(
            "primary::save_transaction_shared",
            tokio::time::timeout(bound, client.save_transaction_shared("sp".to_string())).await,
        );
        check_usage(
            "primary::cursor_open",
            tokio::time::timeout(bound, async {
                client
                    .cursor_open(
                        "SELECT 1",
                        CursorScrollOption::FORWARD_ONLY,
                        CursorConcurrency::READONLY,
                        1,
                        None,
                        None,
                    )
                    .await
                    .map(drop)
            })
            .await,
        );

        client.write_streamed_chunk(&[0x41, 0x00]).await.unwrap();
        let done = client.end_streamed_param().await.unwrap();
        assert!(matches!(
            done,
            StreamedParamStatus::Complete(StatementResult::Rows)
        ));
        assert_eq!(expect_int(&client.next_row().await.unwrap().unwrap()), 1);
        client.close_query().await.unwrap();
    }

    // 4. MarsSessionLease with an active streamed write.
    {
        let handle = client.mars_handle().unwrap();
        let mut lease = handle.acquire_session(false, None, None).await.unwrap();
        let status = lease
            .begin_sp_executesql(STREAMED_CARRIER.to_string(), vec![streamed_value()], ())
            .await
            .unwrap();
        assert!(matches!(status, StreamedParamStatus::NeedData { .. }));

        check_usage(
            "lease::begin_transaction_shared",
            tokio::time::timeout(
                bound,
                lease.begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ()),
            )
            .await,
        );
        check_usage(
            "lease::commit_transaction_shared",
            tokio::time::timeout(bound, lease.commit_transaction_shared(None, ())).await,
        );
        check_usage(
            "lease::rollback_transaction_shared",
            tokio::time::timeout(bound, lease.rollback_transaction_shared(None, ())).await,
        );
        check_usage(
            "lease::save_transaction_shared",
            tokio::time::timeout(bound, lease.save_transaction_shared("sp".to_string())).await,
        );
        check_usage(
            "lease::cursor_open",
            tokio::time::timeout(bound, async {
                lease
                    .cursor_open(
                        "SELECT 1",
                        CursorScrollOption::FORWARD_ONLY,
                        CursorConcurrency::READONLY,
                        1,
                        None,
                        None,
                    )
                    .await
                    .map(drop)
            })
            .await,
        );

        lease.write_streamed_chunk(&[0x41, 0x00]).await.unwrap();
        let done = lease.end_streamed_param().await.unwrap();
        assert!(matches!(
            done,
            StreamedParamStatus::Complete(StatementResult::Rows)
        ));
        assert_eq!(expect_int(&lease.next_row().await.unwrap().unwrap()), 1);
        lease.close_query().await.unwrap();
        lease.release();
    }

    // No transaction manager packet (0x0E) went out for any rejected call.
    assert_eq!(request_count(&store, 0x0E).await, 0);

    // 5. Positive control: a separate handle's `*_transaction_shared` waits for
    //    another request's streamed write to finish instead of rejecting.
    {
        let mut req = client.create_request().unwrap();
        let status = req
            .begin_sp_executesql(STREAMED_CARRIER.to_string(), vec![streamed_value()], ())
            .await
            .unwrap();
        assert!(matches!(status, StreamedParamStatus::NeedData { .. }));

        let (begun, ended) = tokio::join!(
            client.begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ()),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                req.write_streamed_chunk(&[0x41, 0x00]).await?;
                req.end_streamed_param().await
            }
        );
        begun.expect("cross-handle begin_transaction_shared succeeds once sibling finishes stream");
        assert!(matches!(
            ended.unwrap(),
            StreamedParamStatus::Complete(StatementResult::Rows)
        ));
        req.close_query().await.unwrap();
        client.commit_transaction_shared(None, ()).await.unwrap();
    }

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    let objections = mock_objections(&store).await;
    assert!(objections.is_empty(), "{objections:?}");
    assert!(failures.is_empty(), "{failures:#?}");
}

/// After idle MARS session recovery — whether triggered by the primary itself
/// or by a sibling `TdsRequest` — the primary client's physical connection ID,
/// `ConnectionTrace`, and negotiated feature settings reflect the replacement
/// physical connection. `execute_stored_procedure_on_connection(..., old_id)`
/// rejects the stale ID with `UsageError` without sending an RPC on the
/// replacement connection, while the new ID succeeds.
#[tokio::test]
async fn mock_mars_recovery_refreshes_connection_identity_trace_and_negotiated_settings() {
    use mssql_tds::trace_context::ConnectionTrace;

    for sibling_recovers in [false, true] {
        let case = format!("sibling_recovers={sibling_recovers}");
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT 1", int_rows_response("v", &[1]));
            reg.register("dbo.sp_affinity", int_rows_response("v", &[7]));
            reg.set_session_recovery(true);
            reg.set_json_ack(None);
        }
        let trace = std::sync::Arc::new(ConnectionTrace::default());
        let mut ctx = mars_context(addr);
        ctx.connect_retry_count = 1;
        ctx.connect_retry_interval = 0;
        ctx.set_connection_trace(std::sync::Arc::clone(&trace));
        let mut client = connect_client(ctx, addr).await.expect("MARS connect");

        let old_id = client.client_connection_id();
        assert_eq!(trace.client_connection_id(), Some(old_id), "{case}");
        assert_eq!(client.negotiated_json_version(), None, "{case}");

        // Replacement physical login negotiates JSON v1.
        registry.lock().await.set_json_ack(Some(vec![1]));
        let mut sibling = client.create_request().unwrap();
        client.abort_mars_transport();
        assert!(client.mars_awaits_recovery(), "{case}");

        if sibling_recovers {
            assert_eq!(
                sibling.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows,
                "{case}"
            );
            sibling.close_query().await.unwrap();
            assert_eq!(client.connection_recovery_count(), 1, "{case}");
            // Even before any primary command runs, the idle primary and trace
            // must reflect the replacement physical connection.
            let new_id = client.client_connection_id();
            assert_ne!(new_id, old_id, "{case}: idle primary kept old id");
            assert_eq!(
                trace.client_connection_id(),
                Some(new_id),
                "{case}: trace kept old id after sibling recovery"
            );
            assert_eq!(
                client.negotiated_json_version(),
                Some(1),
                "{case}: idle primary kept old json version"
            );
        }
        drop(sibling);

        let stale_err = client
            .execute_stored_procedure_on_connection(
                "dbo.sp_affinity".to_string(),
                None,
                None,
                (),
                old_id,
            )
            .await
            .expect_err(&format!("{case}: old connection id must be rejected"));
        assert!(
            matches!(stale_err, Error::UsageError(_)),
            "{case}: expected UsageError, got {stale_err:?}"
        );
        assert_eq!(client.connection_recovery_count(), 1, "{case}");
        assert_eq!(
            client.active_mars_request_count(),
            0,
            "{case}: rejected affinity RPC must release primary session"
        );
        let new_id = client.client_connection_id();
        assert_ne!(new_id, old_id, "{case}");
        assert_eq!(trace.client_connection_id(), Some(new_id), "{case}");
        assert_eq!(client.negotiated_json_version(), Some(1), "{case}");

        let sent_on_recovered = requests_on_the_recovered_connection(&store).await;
        assert!(
            sent_on_recovered.iter().all(|(ty, _)| *ty != 0x03),
            "{case}: stale-id RPC must not be sent on replacement connection: {sent_on_recovered:?}"
        );

        // Positive control: the replacement connection's ID succeeds and sends the RPC.
        let ok = client
            .execute_stored_procedure_on_connection(
                "dbo.sp_affinity".to_string(),
                None,
                None,
                (),
                new_id,
            )
            .await
            .unwrap();
        assert_eq!(ok, StatementResult::Rows, "{case}");
        assert_eq!(
            expect_int(&client.next_row().await.unwrap().unwrap()),
            7,
            "{case}"
        );
        client.close_query().await.unwrap();
        let sent_after = requests_on_the_recovered_connection(&store).await;
        assert_eq!(
            sent_after.iter().filter(|(ty, _)| *ty == 0x03).count(),
            1,
            "{case}: {sent_after:?}"
        );

        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "{case}: {objections:?}");
    }
}

/// Finishing a command through `TdsRequest::acquire_session_mut` leaves the
/// session attached to the request. Calling either request `BEGIN` method
/// afterwards must settle that finished session (and any acknowledged reset
/// carrier guard) before shared transaction admission so a pending empty-EOM
/// tail does not race `TM_BEGIN` (SQL Server error 3988), while an open result
/// set stays attached and readable. A retained `MarsSessionLease`'s own
/// `&mut self` transaction request drains its session's tail before writing.
#[tokio::test]
async fn mock_mars_request_begin_settles_acquire_session_mut_tail_and_reset_before_tm() {
    use mssql_tds::message::transaction_management::TransactionIsolationLevel;

    // 1 & 2. Both TdsRequest BEGIN methods settle a finished acquire_session_mut
    // command whose empty EOM tail is delayed, avoiding 3988.
    for if_none in [false, true] {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig {
                empty_eom_after_response: true,
                empty_eom_delay: Some(Duration::from_millis(200)),
                ..Default::default()
            })
            .await;
        registry
            .lock()
            .await
            .register("SELECT 1", int_rows_response("v", &[1]));

        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        let mut request = client.create_request().unwrap();
        {
            let session = request.acquire_session_mut(true, None, None).await.unwrap();
            assert_eq!(
                session.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            assert_eq!(expect_int(&session.next_row().await.unwrap().unwrap()), 1);
            assert!(session.next_row().await.unwrap().is_none());
            session.close_query().await.unwrap();
        }

        if if_none {
            assert!(
                request
                    .begin_transaction_if_none(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await
                    .unwrap(),
                "begin_transaction_if_none must succeed after settling tail"
            );
        } else {
            request
                .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .unwrap();
        }
        assert!(request.has_active_transaction());
        assert!(client.has_active_transaction());
        let settled = client.mars_unparsed_settlements().unwrap();
        assert_eq!(settled.attentions, 0, "if_none={if_none}: {settled:?}");
        assert!(settled.tails >= 1, "if_none={if_none}: {settled:?}");

        let smp = first_smp_details(&store).await;
        assert!(
            smp.tm_requests_beside_pending.is_empty(),
            "if_none={if_none}: TM sent beside pending response: {:?}",
            smp.tm_requests_beside_pending
        );

        client.commit_transaction_shared(None, ()).await.unwrap();
        drop(request);
        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "if_none={if_none}: {objections:?}");
    }

    // 3. An acknowledged reset carried via acquire_session_mut (with delayed tail)
    // must settle its reset guard and tail before request BEGIN, avoiding a
    // ResetPhase::InFlight self-deadlock and 3988.
    {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig {
                empty_eom_after_response: true,
                empty_eom_delay: Some(Duration::from_millis(200)),
                ..Default::default()
            })
            .await;
        registry
            .lock()
            .await
            .register("SELECT 1", int_rows_response("v", &[1]));

        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        client.try_prepare_reset_connection(false).unwrap();
        let mut request = client.create_request().unwrap();
        {
            let session = request.acquire_session_mut(true, None, None).await.unwrap();
            assert_eq!(
                session.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            assert_eq!(expect_int(&session.next_row().await.unwrap().unwrap()), 1);
            assert!(session.next_row().await.unwrap().is_none());
            session.close_query().await.unwrap();
        }

        request
            .begin_transaction_with_options(
                TransactionIsolationLevel::ReadCommitted,
                None,
                ExecuteOptions {
                    timeout: Some(5),
                    ..Default::default()
                },
            )
            .await
            .expect("request BEGIN must settle acked reset guard instead of self-deadlocking");
        assert!(request.has_active_transaction());
        assert!(!client.reset_pending());

        let smp = first_smp_details(&store).await;
        assert_eq!(smp.reset_connection_count, 1);
        assert!(
            smp.tm_requests_beside_pending.is_empty(),
            "TM sent beside pending response: {:?}",
            smp.tm_requests_beside_pending
        );

        client.commit_transaction_shared(None, ()).await.unwrap();
        drop(request);
        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "{objections:?}");
    }

    // 4. An open result set acquired via acquire_session_mut (including one that
    // carried an acknowledged RESETCONNECTIONSKIPTRAN) must settle its reset
    // guard while keeping the open result set attached and readable across
    // request BEGIN.
    {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        registry
            .lock()
            .await
            .register("SELECT 1, 2", int_rows_response("v", &[11, 22]));

        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        client
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
            .await
            .unwrap();
        client.try_prepare_reset_connection(true).unwrap();
        let mut request = client.create_request().unwrap();
        {
            let session = request.acquire_session_mut(true, None, None).await.unwrap();
            assert_eq!(
                session
                    .execute("SELECT 1, 2".to_string(), ())
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            assert_eq!(expect_int(&session.next_row().await.unwrap().unwrap()), 11);
        }

        assert!(
            !request
                .begin_transaction_if_none(
                    TransactionIsolationLevel::ReadCommitted,
                    None,
                    ExecuteOptions {
                        timeout: Some(5),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
        );
        request
            .begin_transaction_with_options(
                TransactionIsolationLevel::ReadCommitted,
                None,
                ExecuteOptions {
                    timeout: Some(5),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!client.reset_pending());
        assert!(request.has_open_batch());
        assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 22);
        assert!(request.next_row().await.unwrap().is_none());

        let smp = first_smp_details(&store).await;
        assert_eq!(smp.reset_connection_count, 1);

        client.commit_transaction_shared(None, ()).await.unwrap();
        drop(request);
        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "{objections:?}");
    }

    // 5. Control: a retained MarsSessionLease's own &mut self BEGIN/COMMIT drains
    // its session's delayed empty EOM tail before writing the TM packet.
    {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig {
                empty_eom_after_response: true,
                empty_eom_delay: Some(Duration::from_millis(200)),
                ..Default::default()
            })
            .await;
        registry
            .lock()
            .await
            .register("SELECT 1", int_rows_response("v", &[1]));

        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        let handle = client.mars_handle().unwrap();
        let mut lease = handle.acquire_session(false, None, None).await.unwrap();
        assert_eq!(
            lease.execute("SELECT 1".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(expect_int(&lease.next_row().await.unwrap().unwrap()), 1);
        assert!(lease.next_row().await.unwrap().is_none());
        lease.close_query().await.unwrap();

        lease
            .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
            .await
            .unwrap();
        lease.commit_transaction(None, None).await.unwrap();
        let smp = first_smp_details(&store).await;
        assert!(
            smp.tm_requests_beside_pending.is_empty(),
            "lease TM sent beside pending response: {:?}",
            smp.tm_requests_beside_pending
        );

        lease.release();
        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "{objections:?}");
    }

    // 6. Dropping a command future started directly on `acquire_session_mut`
    // marks the attached session interrupted; request BEGIN must settle it via
    // `discard_interrupted()` before shared admission instead of sending
    // TM_BEGIN beside the pending query.
    {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        registry.lock().await.register(
            "SELECT 1",
            int_rows_response("v", &[1]).with_delay(Duration::from_millis(400)),
        );

        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        let mut request = client.create_request().unwrap();
        {
            let session = request.acquire_session_mut(true, None, None).await.unwrap();
            {
                let exec = session.execute("SELECT 1".to_string(), ());
                tokio::pin!(exec);
                tokio::select! {
                    res = &mut exec => panic!("expected delayed SELECT 1 to remain in flight: {res:?}"),
                    () = async {
                        loop {
                            let sent = {
                                let s = store.lock().await;
                                s.all()
                                    .keys()
                                    .next()
                                    .and_then(|&id| s.smp_details(id))
                                    .is_some_and(|d| d.tds_packets.iter().any(|p| p.packet_type == 0x01))
                            };
                            if sent {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    } => {}
                }
            }
            assert!(!session.has_open_batch());
        }

        request
            .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
            .await
            .expect(
                "request BEGIN must settle dropped acquire_session_mut command before TM_BEGIN",
            );
        assert!(request.has_active_transaction());
        let settled = client.mars_unparsed_settlements().unwrap();
        assert_eq!(settled.attentions, 1, "{settled:?}");
        let smp = first_smp_details(&store).await;
        assert!(
            smp.tm_requests_beside_pending.is_empty(),
            "TM sent beside unsettled dropped command: {:?}",
            smp.tm_requests_beside_pending
        );

        client.commit_transaction_shared(None, ()).await.unwrap();
        drop(request);
        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "{objections:?}");
    }
}

/// Calling any `&self` `*_transaction_shared` method on a MARS child session
/// (`MarsSessionLease` or `TdsRequest::acquire_session_mut`) must fail fast
/// with `UsageError` rather than deadlocking on that session's/request's own
/// `ResetCarrierGuard` (which `&self` cannot settle) or racing a pending tail,
/// while the mutable transaction API on the lease/request and `*_transaction_shared`
/// on the primary client continue to work cleanly.
#[tokio::test]
async fn mock_mars_child_session_rejects_shared_transaction_methods() {
    use mssql_tds::message::transaction_management::TransactionIsolationLevel;

    let bound = Duration::from_millis(500);
    let mut failures: Vec<String> = Vec::new();
    let mut check_usage =
        |label: &str, outcome: Result<mssql_tds::core::TdsResult<()>, _>| match outcome {
            Ok(Err(Error::UsageError(_))) => {}
            Ok(other) => failures.push(format!("{label}: expected UsageError, got {other:?}")),
            Err(_) => failures.push(format!("{label}: timed out (self-deadlock)")),
        };

    // 1. Reset-carrying MarsSessionLease after execute + close_query (reset_acked
    // is set, lease_reset_guard still held): all 4 *_transaction_shared fail fast
    // with UsageError; mutable lease.begin_transaction/commit_transaction work.
    {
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
        let mut lease = handle.acquire_session(false, None, None).await.unwrap();
        assert_eq!(
            lease.execute("SELECT 1".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(expect_int(&lease.next_row().await.unwrap().unwrap()), 1);
        assert!(lease.next_row().await.unwrap().is_none());
        lease.close_query().await.unwrap();

        check_usage(
            "reset_lease::begin_transaction_shared",
            tokio::time::timeout(
                bound,
                lease.begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ()),
            )
            .await,
        );
        check_usage(
            "reset_lease::commit_transaction_shared",
            tokio::time::timeout(bound, lease.commit_transaction_shared(None, ())).await,
        );
        check_usage(
            "reset_lease::rollback_transaction_shared",
            tokio::time::timeout(bound, lease.rollback_transaction_shared(None, ())).await,
        );
        check_usage(
            "reset_lease::save_transaction_shared",
            tokio::time::timeout(bound, lease.save_transaction_shared("sp".to_string())).await,
        );

        lease
            .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
            .await
            .unwrap();
        lease.commit_transaction(None, None).await.unwrap();
        lease.release();

        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "{objections:?}");
    }

    // 2. Reset-carrying acquire_session_mut child client after execute + close_query
    // (outer TdsRequest::reset_guard still held): all 4 *_transaction_shared fail
    // fast with UsageError; outer request.begin_transaction_with_options works.
    {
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
        let mut request = client.create_request().unwrap();
        {
            let session = request.acquire_session_mut(true, None, None).await.unwrap();
            assert_eq!(
                session.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            assert_eq!(expect_int(&session.next_row().await.unwrap().unwrap()), 1);
            assert!(session.next_row().await.unwrap().is_none());
            session.close_query().await.unwrap();

            check_usage(
                "reset_acquire_session_mut::begin_transaction_shared",
                tokio::time::timeout(
                    bound,
                    session.begin_transaction_shared(
                        TransactionIsolationLevel::ReadCommitted,
                        None,
                        (),
                    ),
                )
                .await,
            );
            check_usage(
                "reset_acquire_session_mut::commit_transaction_shared",
                tokio::time::timeout(bound, session.commit_transaction_shared(None, ())).await,
            );
            check_usage(
                "reset_acquire_session_mut::rollback_transaction_shared",
                tokio::time::timeout(bound, session.rollback_transaction_shared(None, ())).await,
            );
            check_usage(
                "reset_acquire_session_mut::save_transaction_shared",
                tokio::time::timeout(bound, session.save_transaction_shared("sp".to_string()))
                    .await,
            );
        }

        request
            .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
            .await
            .unwrap();
        client.commit_transaction_shared(None, ()).await.unwrap();
        drop(request);

        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "{objections:?}");
    }

    // 3. Ordinary (non-reset) MarsSessionLease rejects all 4 *_transaction_shared
    // uniformly, while primary client *_transaction_shared succeeds across all 4.
    {
        let (addr, _registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        let handle = client.mars_handle().unwrap();
        let lease = handle.acquire_session(false, None, None).await.unwrap();

        check_usage(
            "plain_lease::begin_transaction_shared",
            tokio::time::timeout(
                bound,
                lease.begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ()),
            )
            .await,
        );
        check_usage(
            "plain_lease::commit_transaction_shared",
            tokio::time::timeout(bound, lease.commit_transaction_shared(None, ())).await,
        );
        check_usage(
            "plain_lease::rollback_transaction_shared",
            tokio::time::timeout(bound, lease.rollback_transaction_shared(None, ())).await,
        );
        check_usage(
            "plain_lease::save_transaction_shared",
            tokio::time::timeout(bound, lease.save_transaction_shared("sp".to_string())).await,
        );
        lease.release();

        client
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
            .await
            .unwrap();
        client
            .save_transaction_shared("sp1".to_string())
            .await
            .unwrap();
        client.rollback_transaction_shared(None, ()).await.unwrap();
        client
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
            .await
            .unwrap();
        client.commit_transaction_shared(None, ()).await.unwrap();

        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "{objections:?}");
    }

    assert!(failures.is_empty(), "{failures:#?}");
}

/// Without `start_timeout()`, a MARS internal-transaction bulk copy's
/// settlement wait (`claim_internal_mars_transaction`) must be deducted from
/// the subsequent batch timeout (a 2 s copy waiting 1 s for a settling session
/// and 1.5 s for its bulk response must time out at ~2 s instead of succeeding
/// at 2.5 s), while a response fitting in the remaining budget still succeeds
/// and an already-started `start_timeout()` is not double-charged.
#[tokio::test]
async fn mock_mars_bulk_copy_deducts_settlement_wait_from_batch_timeout() {
    use mssql_tds::connection::bulk_copy::BulkCopy;

    #[derive(Clone, Copy, Debug)]
    struct Case {
        label: &'static str,
        on_request_session: bool,
        started_early: bool,
        timeout_secs: u64,
        bulk_delay_ms: u64,
        expect_timeout: bool,
    }

    let cases = [
        Case {
            label: "primary_at_write_overruns",
            on_request_session: false,
            started_early: false,
            timeout_secs: 2,
            bulk_delay_ms: 1500,
            expect_timeout: true,
        },
        Case {
            label: "primary_at_write_fits",
            on_request_session: false,
            started_early: false,
            timeout_secs: 2,
            bulk_delay_ms: 350,
            expect_timeout: false,
        },
        Case {
            label: "request_session_at_write_overruns",
            on_request_session: true,
            started_early: false,
            timeout_secs: 2,
            bulk_delay_ms: 1500,
            expect_timeout: true,
        },
        Case {
            label: "request_session_at_write_fits",
            on_request_session: true,
            started_early: false,
            timeout_secs: 2,
            bulk_delay_ms: 350,
            expect_timeout: false,
        },
        Case {
            label: "primary_started_early_fits_no_double_charge",
            on_request_session: false,
            started_early: true,
            timeout_secs: 3,
            bulk_delay_ms: 1300,
            expect_timeout: false,
        },
        Case {
            label: "primary_started_early_overruns",
            on_request_session: false,
            started_early: true,
            timeout_secs: 2,
            bulk_delay_ms: 1500,
            expect_timeout: true,
        },
    ];

    let run_case = |case: Case| async move {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        let settle_delay = Duration::from_millis(1000);
        {
            let mut reg = registry.lock().await;
            reg.register(
                "SELECT SETTLING",
                int_rows_response("v", &[1]).with_delay(Duration::from_secs(5)),
            );
            reg.register(
                ATTENTION_DELAY_KEY,
                QueryResponse::select_one().with_delay(settle_delay),
            );
            reg.register(ENV_PROBE, env_probe_response("master", "us_english"));
            reg.register(
                "INSERT BULK [dbo].[t] ([id] int)",
                QueryResponse::new(Vec::new(), Vec::new())
                    .with_delay(Duration::from_millis(case.bulk_delay_ms)),
            );
            reg.set_update_count("INSERT BULK [dbo].[t] ([id] int)", 0);
        }

        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        // For request-session rows, acquire the session BEFORE dropping the
        // settling sibling so admission is instant and only the settlement wait
        // consumes time inside write_to_server_zerocopy.
        let mut session_req = if case.on_request_session {
            let mut req = client.create_request().unwrap();
            let _ = req.acquire_session_mut(true, Some(30), None).await.unwrap();
            Some(req)
        } else {
            None
        };

        let mut settling = client.create_request().unwrap();
        let interrupted =
            drop_once_received(&store, settling.execute("SELECT SETTLING".to_string(), ())).await;
        assert!(interrupted.is_none(), "{}: delayed query", case.label);
        drop(settling);
        // Wait until the sibling's ATTENTION reaches the mock (so its 1 s
        // delayed ACK is already armed), then clear ATTENTION_DELAY_KEY so a
        // bulk-load timeout's own ATTENTION finishes promptly.
        wait_for_smp_details(&store, |smp| {
            smp.tds_packets.iter().any(|p| p.packet_type == 0x06)
        })
        .await;
        registry.lock().await.register(
            ATTENTION_DELAY_KEY,
            QueryResponse::select_one().with_delay(Duration::ZERO),
        );

        let rows = [GatedIntRow {
            value: 1,
            gate: None,
        }];
        let timeout = Duration::from_secs(case.timeout_secs);
        let started = std::time::Instant::now();
        let outcome = if let Some(req) = session_req.as_mut() {
            let session = req.acquire_session_mut(true, Some(30), None).await.unwrap();
            let mut bulk = BulkCopy::new(session, "dbo.t")
                .timeout(timeout)
                .use_internal_transaction(true)
                .with_destination_metadata_for_test(int_destination());
            if case.started_early {
                bulk.start_timeout_at(started);
            }
            bulk.write_to_server_zerocopy(rows).await.map(drop)
        } else {
            let mut bulk = BulkCopy::new(&mut client, "dbo.t")
                .timeout(timeout)
                .use_internal_transaction(true)
                .with_destination_metadata_for_test(int_destination());
            if case.started_early {
                bulk.start_timeout_at(started);
            }
            bulk.write_to_server_zerocopy(rows).await.map(drop)
        };
        let took = started.elapsed();

        drop(session_req);
        let active_txn = client.has_active_transaction();
        let dead = client.is_connection_dead();
        let _ = client.close_connection().await;
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        (case, outcome, took, active_txn, dead, objections)
    };

    let results = futures::future::join_all(cases.into_iter().map(run_case)).await;
    let mut failures = Vec::new();
    for (case, outcome, took, active_txn, dead, objections) in results {
        let timeout = Duration::from_secs(case.timeout_secs);
        let ok = if case.expect_timeout {
            matches!(outcome, Err(Error::TimeoutError(_)))
                && took >= timeout - Duration::from_millis(150)
                && took < timeout + Duration::from_millis(600)
        } else {
            outcome.is_ok()
                && took
                    >= Duration::from_millis(900 + case.bulk_delay_ms)
                        .saturating_sub(Duration::from_millis(150))
                && took < timeout + Duration::from_millis(200)
        };
        if !ok || active_txn || dead || !objections.is_empty() {
            failures.push(format!(
                "{}: outcome={outcome:?} took={took:?} active_txn={active_txn} dead={dead} objections={objections:?}",
                case.label
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Dropping an awaited operation mid-flight on a MARS child session
/// (`MarsSessionLease` or `TdsRequest::acquire_session_mut`) loses that
/// session's parser/send state and must poison the child session so every
/// subsequent read, sync `try_*`, command, lifecycle, transaction, cursor, or
/// streamed call on it fails with `UsageError` (while `cancel_streamed_write`
/// is a safe no-op), rather than returning `RowEnded` or misparsing leftover
/// bytes. Releasing the lease or returning to `TdsRequest` still settles the
/// session cleanly without retiring the MARS connection, and legitimate nested
/// calls on a healthy lease continue to work.
#[tokio::test]
async fn mock_mars_dropped_child_session_call_poisons_lease_and_request_session() {
    use futures::FutureExt;
    use mssql_tds::connection::cursor_ops::CursorClient;
    use mssql_tds::cursor::{CursorConcurrency, CursorScrollOption};

    // 1. MarsSessionLease::read_row_column dropped mid-row poisons every
    // subsequent direct operation on the lease until release settles it.
    {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT WIDE", wide_row_response());
            reg.register("SELECT 9", int_rows_response("v", &[9]));
            reg.register(ENV_PROBE, env_probe_response("master", "us_english"));
        }
        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        let handle = client.mars_handle().unwrap();
        let mut lease = handle.acquire_session(false, None, None).await.unwrap();

        // Legitimate nested calls on a healthy lease succeed (close_query drains,
        // try_peek_past_current_row calls try_next_row_cursor).
        assert_eq!(
            lease.execute("SELECT 9".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        let _ = lease.try_peek_past_current_row().unwrap();
        lease.close_query().await.unwrap();

        assert_eq!(
            lease.execute("SELECT WIDE".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert!(lease.next_row_cursor().await.unwrap());
        assert!(
            lease.read_row_column(1).now_or_never().is_none(),
            "column 1 lies past the initial receive window"
        );

        let bound = Duration::from_secs(2);
        let mut failures: Vec<String> = Vec::new();
        let mut check_timed =
            |label: &str, res: Result<mssql_tds::core::TdsResult<()>, ()>| match res {
                Ok(Err(Error::UsageError(msg))) if msg.contains("interrupted") => {}
                Ok(other) => failures.push(format!(
                    "{label}: expected interrupted UsageError, got {other:?}"
                )),
                Err(()) => failures.push(format!("{label}: timed out on corrupted stream")),
            };

        check_timed(
            "read_row_column",
            tokio::time::timeout(bound, lease.read_row_column(1))
                .await
                .map(|r| r.map(drop))
                .map_err(|_| ()),
        );
        check_timed(
            "try_read_row_column (sticky)",
            Ok(lease.try_read_row_column(1).map(drop)),
        );
        check_timed(
            "next_row_cursor",
            tokio::time::timeout(bound, lease.next_row_cursor())
                .await
                .map(|r| r.map(drop))
                .map_err(|_| ()),
        );
        check_timed(
            "try_next_row_cursor",
            Ok(lease.try_next_row_cursor().map(drop)),
        );
        check_timed(
            "advance",
            tokio::time::timeout(bound, lease.advance())
                .await
                .map(|r| r.map(drop))
                .map_err(|_| ()),
        );
        check_timed(
            "execute",
            tokio::time::timeout(bound, lease.execute("SELECT 9".to_string(), ()))
                .await
                .map(|r| r.map(drop))
                .map_err(|_| ()),
        );
        check_timed(
            "close_query",
            tokio::time::timeout(bound, lease.close_query())
                .await
                .map_err(|_| ()),
        );
        check_timed(
            "cancel_query",
            tokio::time::timeout(bound, lease.cancel_query(5))
                .await
                .map_err(|_| ()),
        );
        check_timed(
            "abandon_query",
            tokio::time::timeout(bound, lease.abandon_query(5))
                .await
                .map_err(|_| ()),
        );
        check_timed(
            "send_attention_with_timeout",
            tokio::time::timeout(
                bound,
                lease.send_attention_with_timeout(Duration::from_secs(5)),
            )
            .await
            .map(|r| r.map(drop))
            .map_err(|_| ()),
        );
        check_timed(
            "begin_transaction",
            tokio::time::timeout(
                bound,
                lease.begin_transaction(TransactionIsolationLevel::ReadCommitted, None),
            )
            .await
            .map_err(|_| ()),
        );
        check_timed(
            "cursor_open",
            tokio::time::timeout(
                bound,
                lease.cursor_open(
                    "SELECT 9",
                    CursorScrollOption::FORWARD_ONLY,
                    CursorConcurrency::READONLY,
                    0,
                    None,
                    None,
                ),
            )
            .await
            .map(|r| r.map(drop))
            .map_err(|_| ()),
        );
        check_timed("write_streamed_null", Ok(lease.write_streamed_null()));
        // Must be a safe no-op on a poisoned child session (no wire writes).
        tokio::time::timeout(bound, lease.cancel_streamed_write())
            .await
            .expect("cancel_streamed_write must not block on poisoned child session");
        assert!(failures.is_empty(), "{failures:#?}");

        // Releasing settles the session cleanly and keeps the connection alive.
        lease.release();
        client.wait_for_mars_idle(Some(5), None).await.unwrap();
        assert_eq!(client.mars_unparsed_settlements().unwrap().attentions, 1);
        assert!(!client.is_connection_dead());

        assert_eq!(
            client.execute("SELECT 9".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(expect_int(&client.next_row().await.unwrap().unwrap()), 9);
        client.close_query().await.unwrap();

        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "{objections:?}");
    }

    // 2. Direct calls on an interrupted `acquire_session_mut` child client fail
    // with UsageError too, and control returning to `TdsRequest` still settles
    // the session and recovers the request handle for the next command.
    {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT WIDE", wide_row_response());
            reg.register("SELECT 9", int_rows_response("v", &[9]));
            reg.register(ENV_PROBE, env_probe_response("master", "us_english"));
        }
        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        let mut request = client.create_request().unwrap();
        {
            let session = request.acquire_session_mut(true, None, None).await.unwrap();
            session
                .execute("SELECT WIDE".to_string(), ())
                .await
                .unwrap();
            assert!(session.next_row_cursor().await.unwrap());
            assert!(session.read_row_column(1).now_or_never().is_none());

            let r1 = session.read_row_column(1).await;
            assert!(
                matches!(&r1, Err(Error::UsageError(m)) if m.contains("interrupted")),
                "direct read_row_column after drop: {r1:?}"
            );
            let r2 = session.execute("SELECT 9".to_string(), ()).await;
            assert!(
                matches!(&r2, Err(Error::UsageError(m)) if m.contains("interrupted")),
                "direct execute after drop: {r2:?}"
            );
        }

        let r3 = request.next_row_cursor().await;
        assert!(
            matches!(&r3, Err(Error::UsageError(m)) if m.contains("interrupted")),
            "TdsRequest::next_row_cursor after session drop: {r3:?}"
        );
        client.wait_for_mars_idle(Some(5), None).await.unwrap();
        assert_eq!(client.mars_unparsed_settlements().unwrap().attentions, 1);

        request.execute("SELECT 9".to_string(), ()).await.unwrap();
        assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 9);
        request.close_query().await.unwrap();

        drop(request);
        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        let objections = mock_objections(&store).await;
        assert!(objections.is_empty(), "{objections:?}");
    }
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

/// Fails on any rule the mock recorded the client breaking on the test's
/// connections (`SmpConnectionDetails::protocol_violations`), once each has
/// ended: a breach that closes a connection is recorded as it ends.
async fn assert_no_protocol_violations(
    store: &std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        {
            let store = store.lock().await;
            let ids: Vec<u64> = store.all().keys().copied().collect();
            if ids.iter().all(|&id| store.is_transport_closed(id)) {
                for id in ids {
                    if let Some(smp) = store.smp_details(id) {
                        assert!(
                            smp.protocol_violations.is_empty(),
                            "connection {id}: {:?}",
                            smp.protocol_violations
                        );
                    }
                }
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a connection is still open"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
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
        assert_no_protocol_violations(&store).await;
    }
}

#[tokio::test]
async fn mock_mars_non_mars_client_rejects_create_request() {
    let (addr, _reg, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let mut ctx = mars_context(addr);
    ctx.mars_enabled = false;

    let mut client = connect_client(ctx, addr).await.expect("non-MARS connect");
    assert!(!client.is_mars_enabled());
    assert!(matches!(client.create_request(), Err(Error::UsageError(_))));
    client.close_connection().await.unwrap();

    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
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
    // The FIN follows the response's last packet.
    wait_until(|| r1.session_closed_by_server(), "the server's FIN").await;
    r1.close_query().await.unwrap();
    assert_eq!(
        client.mars_cached_session_count(),
        0,
        "a session the server closed is not cached"
    );

    let (mut r2, _) = client
        .execute_request("SELECT 1".to_string(), ())
        .await
        .unwrap();
    assert_eq!(expect_int(&r2.next_row().await.unwrap().unwrap()), 1);
    r2.close_query().await.unwrap();

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;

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
    let (addr, registry, store, shutdown_tx, server_handle) = start_mars_server(cfg).await;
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
    assert_no_protocol_violations(&store).await;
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
    std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let cfg = SmpMockConfig {
        empty_eom_after_response: empty_eom,
        ..Default::default()
    };
    let (addr, registry, store, shutdown_tx, server_handle) = start_mars_server(cfg).await;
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
    (client, holder, store, shutdown_tx, server_handle)
}

/// After the response ended, the server's FIN leaves nothing unread: the
/// session is closed once the packets framing the response are read, its
/// admission released, and the transaction, environment and session recovery
/// carry on. The COMMIT may find that session still settling and waits for it.
async fn assert_closed_session_settled_cleanly(
    mut client: TdsClient,
    mut holder: TdsRequest,
    store: std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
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
    assert_no_protocol_violations(&store).await;
}

#[tokio::test]
async fn mock_mars_server_fin_after_a_request_read_its_response_closes_cleanly() {
    for (empty_eom, dropped) in [(false, false), (true, false), (false, true), (true, true)] {
        let (client, holder, store, shutdown_tx, server_handle) =
            transaction_beside_a_session_the_server_closes(empty_eom).await;
        let mut request = client.create_request().unwrap();
        request.execute("SELECT 2".to_string(), ()).await.unwrap();
        assert_eq!(expect_int(&request.next_row().await.unwrap().unwrap()), 2);
        // The FIN follows the response's last packet; the DONE is read after it.
        wait_until(|| request.session_closed_by_server(), "the server's FIN").await;
        let request = if dropped {
            // Read to its end, then dropped without ending the response.
            assert!(request.next_row().await.unwrap().is_none());
            assert_eq!(
                request.requests_admitted(),
                0,
                "the response's end gave the session back"
            );
            drop(request);
            None
        } else {
            request.close_query().await.unwrap();
            Some(request)
        };
        assert_closed_session_settled_cleanly(client, holder, store, shutdown_tx, server_handle)
            .await;
        drop(request);
    }
}

#[tokio::test]
async fn mock_mars_server_fin_after_a_primary_command_read_its_response_closes_cleanly() {
    for empty_eom in [false, true] {
        let (mut client, holder, store, shutdown_tx, server_handle) =
            transaction_beside_a_session_the_server_closes(empty_eom).await;
        client.execute("SELECT 2".to_string(), ()).await.unwrap();
        assert_eq!(expect_int(&client.next_row().await.unwrap().unwrap()), 2);
        wait_until(
            || client.mars_session_closed_by_server(),
            "the server's FIN",
        )
        .await;
        client.close_query().await.unwrap();
        assert_closed_session_settled_cleanly(client, holder, store, shutdown_tx, server_handle)
            .await;
    }
}

#[tokio::test]
async fn mock_mars_per_sid_cancel_preserves_sibling_requests() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    // More than the receive window, so the server is still sending when r1 is
    // abandoned and only ATTENTION stops it.
    let rows: Vec<i32> = (1..=100_000).collect();
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT A", int_rows_response("v", &rows));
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

    let smp = first_smp_details(&store).await;
    let attentions: Vec<u16> = smp
        .tds_packets
        .iter()
        .filter(|packet| packet.packet_type == 0x06)
        .map(|packet| packet.sid)
        .collect();
    assert_eq!(
        attentions,
        [smp.opened_sids[0]],
        "one ATTENTION, on r1's session"
    );
    assert!(!client.is_connection_dead());
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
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
        assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
}

#[tokio::test]
async fn mock_mars_dirty_drop_in_active_transaction_fails_closed() {
    let (addr, registry, store, shutdown_tx, server_handle) =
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
    assert_no_protocol_violations(&store).await;
}

#[tokio::test]
async fn mock_mars_fatal_error_severity_20_retires_connection() {
    let (addr, registry, store, shutdown_tx, server_handle) =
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
}

/// The primary acknowledges a reset it carried as soon as the token arrives, so
/// a request on the same task runs while the primary's batch is still open.
#[tokio::test]
async fn mock_mars_primary_acknowledges_its_reset_before_draining() {
    let (addr, registry, store, shutdown_tx, server_handle) =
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
    let smp = first_smp_details(&store).await;
    let batch_reset_bits: Vec<u8> = smp
        .tds_packets
        .iter()
        .filter(|packet| packet.packet_type == 0x01)
        .map(|packet| packet.status & 0x18)
        .collect();
    assert_eq!(
        batch_reset_bits,
        [0x08, 0x00],
        "the primary's batch carried the reset"
    );

    drop(request);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
}

/// Admission behind a reset carrier is part of the command, so the command's
/// timeout bounds it.
#[tokio::test]
async fn mock_mars_admission_behind_a_reset_honours_the_command_timeout() {
    let carrier_delay = Duration::from_secs(3);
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
}

/// A transaction request runs on a session of its own that goes back to the
/// cache, so the INFO the server sent with its response must be handed to the
/// client that issued it — failed or not, and replacing the last command's, as
/// on a plain connection.
#[tokio::test]
async fn mock_mars_primary_transaction_requests_keep_their_info_messages() {
    let (addr, registry, store, shutdown_tx, server_handle) =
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
    assert_eq!(
        client.active_mars_request_count(),
        0,
        "BEGIN's session went back"
    );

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
    assert_eq!(
        client.active_mars_request_count(),
        0,
        "COMMIT's session went back"
    );

    registry.lock().await.register(
        mssql_mock_tds::TM_INFO_KEY,
        QueryResponse::new(Vec::new(), Vec::new()),
    );
    client.rollback_transaction(None, None).await.unwrap();
    assert!(messages(&client).is_empty(), "{:?}", messages(&client));
    assert_eq!(
        client.active_mars_request_count(),
        0,
        "ROLLBACK's session went back"
    );

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
}

/// A request that begins a shared transaction reports the INFO that came with
/// the response, beside whatever its last statement left.
#[tokio::test]
async fn mock_mars_request_begin_transaction_keeps_its_info_messages() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    {
        let mut reg = registry.lock().await;
        reg.register(
            mssql_mock_tds::TM_INFO_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_info_tokens(vec![
                mssql_mock_tds::InfoMessage::new(50001, 10, "on begin"),
            ]),
        );
        reg.register(
            "SELECT 1",
            int_rows_response("v", &[1]).with_info_tokens(vec![mssql_mock_tds::InfoMessage::new(
                50002,
                10,
                "from statement",
            )]),
        );
    }
    let client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut request = client.create_request().unwrap();
    request.execute("SELECT 1".to_string(), ()).await.unwrap();
    request.close_query().await.unwrap();

    request
        .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .unwrap();
    let messages: Vec<_> = request
        .info_messages()
        .iter()
        .map(|info| info.message.clone())
        .collect();
    assert_eq!(messages, ["from statement", "on begin"]);
    assert!(client.has_active_transaction());

    drop(request);
    let mut client = client;
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
}

/// Time spent waiting for admission comes out of the command's budget, so a
/// command admitted late has only what is left of its timeout to run. Budgets
/// are charged in whole elapsed seconds.
#[tokio::test]
async fn mock_mars_admission_wait_is_charged_to_the_command_timeout() {
    let (addr, registry, store, shutdown_tx, server_handle) =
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
    assert!(
        elapsed >= Duration::from_millis(2900) && elapsed < Duration::from_millis(3800),
        "{elapsed:?}"
    );
    assert_eq!(
        sql_batches(&first_smp_details(&store).await),
        2,
        "the late query was sent once admitted"
    );

    carrier.close_query().await.unwrap();
    drop((carrier, late));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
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
    let (addr, registry, store, shutdown_tx, server_handle) =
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
    assert_no_protocol_violations(&store).await;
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

    let batches = sql_batches(&first_smp_details(&store).await);
    let started = std::time::Instant::now();
    let result = client
        .execute("SELECT 2".to_string(), timeout_after(1))
        .await;
    let elapsed = started.elapsed();
    assert!(matches!(result, Err(Error::TimeoutError(_))), "{result:?}");
    assert!(
        elapsed >= Duration::from_secs(1) && elapsed < Duration::from_millis(2500),
        "{elapsed:?}"
    );
    assert_eq!(
        sql_batches(&first_smp_details(&store).await),
        batches + 1,
        "only the resync's query was sent"
    );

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
    assert_no_protocol_violations(&store).await;
}

/// A resync that completes is charged to the command that needed it, once: the
/// command runs on what is left of its timeout, on the primary and on a
/// request. Budgets are charged in whole elapsed seconds.
#[tokio::test]
async fn mock_mars_completed_resync_is_charged_to_the_command_once() {
    for primary in [false, true] {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        {
            let mut reg = registry.lock().await;
            reg.register(
                ENV_PROBE,
                env_probe_response("A_DB", "us_english").with_delay(Duration::from_millis(1200)),
            );
            reg.register(
                "SELECT OVERRUN",
                int_rows_response("v", &[1]).with_delay(Duration::from_millis(2500)),
            );
            reg.register(
                "SELECT FITS",
                int_rows_response("v", &[2]).with_delay(Duration::from_millis(1500)),
            );
        }
        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");
        // A 1.2 s resync leaves 2 s of a 3 s budget, which a 2.5 s answer
        // overruns and a 1.5 s answer fits. Charged twice, it would leave 1 s.
        for (sql, fits) in [("SELECT OVERRUN", false), ("SELECT FITS", true)] {
            overlap_database_changes(&mut client, &registry).await;
            let mut request = client.create_request().unwrap();
            let started = std::time::Instant::now();
            let result = if primary {
                client.execute(sql.to_string(), timeout_after(3)).await
            } else {
                request.execute(sql.to_string(), timeout_after(3)).await
            };
            let elapsed = started.elapsed();
            let case = format!("primary {primary}, {sql}");
            assert_eq!(client.current_database(), "A_DB", "{case}: resynced");
            if fits {
                let result = result.unwrap_or_else(|error| panic!("{case}: {error:?}"));
                assert_eq!(result, StatementResult::Rows, "{case}");
                if primary {
                    client.close_query().await.unwrap();
                } else {
                    request.close_query().await.unwrap();
                }
            } else {
                // Not charged, the answer would arrive within the timeout.
                assert!(
                    matches!(result, Err(Error::TimeoutError(_))),
                    "{case}: {result:?}"
                );
                assert!(
                    elapsed >= Duration::from_millis(2900) && elapsed < Duration::from_millis(3800),
                    "{case}: {elapsed:?}"
                );
            }
        }

        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        assert_no_protocol_violations(&store).await;
    }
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
}

/// A batch publishes only the settings it changed: the rest of its copy of
/// the environment predates a change another request published meanwhile,
/// whichever of the two ends first.
#[tokio::test]
async fn mock_mars_batch_publishes_only_the_settings_it_changed() {
    let set_language = "SET LANGUAGE Deutsch; SELECT 1";
    let use_tempdb = "USE tempdb; SELECT 1";
    for language_ends_first in [false, true] {
        let (addr, registry, store, shutdown_tx, server_handle) =
            start_mars_server(SmpMockConfig::default()).await;
        {
            let mut reg = registry.lock().await;
            reg.register(set_language, int_rows_response("v", &[1]));
            reg.set_language_change(set_language, "Deutsch");
            reg.register(use_tempdb, int_rows_response("v", &[1]));
            reg.set_database_change(use_tempdb, "tempdb");
        }
        let mut client = connect_client(mars_context(addr), addr)
            .await
            .expect("MARS connect");

        let mut language = client.create_request().unwrap();
        let mut database = client.create_request().unwrap();
        for (request, sql) in [(&mut language, set_language), (&mut database, use_tempdb)] {
            assert_eq!(
                request.execute(sql.to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
        }
        if language_ends_first {
            language.close_query().await.unwrap();
            database.close_query().await.unwrap();
        } else {
            database.close_query().await.unwrap();
            language.close_query().await.unwrap();
        }
        let case = format!("language ends first: {language_ends_first}");
        assert_eq!(client.current_database(), "tempdb", "{case}");
        assert_eq!(client.current_language(), "Deutsch", "{case}");

        drop((language, database));
        client.close_connection().await.unwrap();
        let _ = shutdown_tx.send(());
        let _ = server_handle.await;
        assert_no_protocol_violations(&store).await;
    }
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
    assert!(client.is_environment_known());

    let mut request = client.create_request().unwrap();
    request.execute("USE B_DB".to_string(), ()).await.unwrap();
    request.close_query().await.unwrap();
    assert_eq!(client.current_database(), "B_DB");
    assert!(client.is_environment_known());

    let mut lease = handle
        .try_acquire_session_now()
        .unwrap()
        .expect("nothing to resync");
    lease.execute("USE C_DB".to_string(), ()).await.unwrap();
    lease.close_query().await.unwrap();
    lease.release();
    assert_eq!(client.current_database(), "C_DB");
    assert!(client.is_environment_known());

    let mut lease = handle.acquire_session(false, None, None).await.unwrap();
    lease.execute("USE D_DB".to_string(), ()).await.unwrap();
    lease.close_query().await.unwrap();
    lease.release();
    assert_eq!(client.current_database(), "D_DB");
    assert!(client.is_environment_known());

    // Admitted as the carrier of an armed reset.
    client.try_prepare_reset_connection(false).unwrap();
    let mut after_reset = client.create_request().unwrap();
    after_reset
        .execute("USE E_DB".to_string(), ())
        .await
        .unwrap();
    after_reset.close_query().await.unwrap();
    assert_eq!(client.current_database(), "E_DB");
    assert!(client.is_environment_known());

    let smp = first_smp_details(&store).await;
    assert_eq!(sql_batches(&smp), 5);
    let batch_reset_bits: Vec<u8> = smp
        .tds_packets
        .iter()
        .filter(|packet| packet.packet_type == 0x01)
        .map(|packet| packet.status & 0x18)
        .collect();
    assert_eq!(
        batch_reset_bits,
        [0, 0, 0, 0, 0x08],
        "USE E_DB carried the reset"
    );

    drop((request, after_reset));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
        assert_no_protocol_violations(&store).await;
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
        assert_no_protocol_violations(&store).await;
    }
}

/// A primary that takes the armed reset for a request failing before anything
/// is sent hands the reset back to the connection, so a recovery that later
/// satisfies the reset leaves none reported pending.
#[tokio::test]
async fn mock_mars_primary_hands_back_a_reset_it_never_sent() {
    use mssql_tds::datatypes::sqltypes::SqlType;
    use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};

    let (addr, registry, store, shutdown_tx, server_handle) =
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
    let admitted = client.requests_admitted();
    let failed = client
        .execute_sp_executesql("SELECT 1".to_string(), vec![overlong_name], ())
        .await;
    assert!(matches!(failed, Err(Error::UsageError(_))), "{failed:?}");
    assert_eq!(
        client.requests_admitted(),
        admitted + 1,
        "admitted as carrier"
    );
    // The call gives back its session, and the reset it never sent, where it returns.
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    const STALL: Duration = Duration::from_millis(300);
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(stalled_first_session(STALL)).await;
    // Six packets: more than the initial window of four (MC-SMP 3.1.3.1).
    let sql = long_batch(5 * MOCK_PACKET_PAYLOAD / 2);
    registry
        .lock()
        .await
        .register(sql.clone(), int_rows_response("v", &[7]));

    let mut client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let started = std::time::Instant::now();
    let (mut request, result) =
        tokio::time::timeout(Duration::from_secs(10), client.execute_request(sql, ()))
            .await
            .expect("the window opens as the mock ACKs")
            .unwrap();
    // Packets 5 and 6 waited for the ACK the mock holds back.
    assert!(started.elapsed() >= STALL, "{:?}", started.elapsed());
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
        assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
}

/// Looks up the destination while another session begins a transaction.
struct BeginsTransactionDuringLookup(TdsRequest);

#[async_trait::async_trait]
impl mssql_tds::test_client_support::MetadataRetriever for BeginsTransactionDuringLookup {
    async fn retrieve_metadata(
        &mut self,
        _client: &mut mssql_tds::connection::tds_client::TdsClient,
        _table_name: &str,
        _timeout_sec: u32,
    ) -> mssql_tds::core::TdsResult<
        Vec<mssql_tds::datatypes::bulk_copy_metadata::BulkCopyColumnMetadata>,
    > {
        self.0
            .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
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
    let other = client.create_request().unwrap();
    let mut bulk = client.create_request().unwrap();
    let session = bulk.acquire_session_mut(true, None, None).await.unwrap();

    let error = mssql_tds::connection::bulk_copy::BulkCopy::with_retriever(
        session,
        "dbo.t",
        Box::new(BeginsTransactionDuringLookup(other)),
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
}

/// Without MARS the mock runs a prepared statement by its handle too: the
/// second execution reuses the handle the first one's `@handle` returned.
#[tokio::test]
async fn mock_prepared_statement_runs_by_its_handle_without_mars() {
    use mssql_tds::connection::tds_client::PreparedStatement;

    let (addr, registry, store, shutdown_tx, server_handle) =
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
    assert_no_protocol_violations(&store).await;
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
            let fins = first_smp_details(&store).await.fins_on_active_requests;
            assert!(fins.is_empty(), "{op:?}, closed {closed}: FIN on {fins:?}");

            drop(request);
            client.close_connection().await.unwrap();
            let _ = shutdown_tx.send(());
            let _ = server_handle.await;
            assert_no_protocol_violations(&store).await;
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
    let fins = first_smp_details(&store).await.fins_on_active_requests;
    assert!(fins.is_empty(), "FIN on {fins:?}");

    lease.release();
    drop(sibling);
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
}

/// A leased session's transaction request whose final DONE arrives within
/// its timeout, but the packet ending its response only after, keeps its
/// outcome and the connection: that packet is read as a settlement reads it,
/// within its own budget, once the outcome is known.
#[tokio::test]
async fn mock_mars_session_lease_transaction_outcome_stands_when_its_response_ends_late() {
    let (addr, registry, store, shutdown_tx, server_handle) =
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

    let started = std::time::Instant::now();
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
    // The packet ending the response came 900 ms after the 400 ms DONE.
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(1200), "{elapsed:?}");
    assert!(!client.has_active_transaction());
    assert!(!client.is_connection_dead());

    lease.release();
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
}

/// A BEGIN that times out after its response began the transaction (its
/// ENVCHANGE came before the ATTENTION) reports that it began one; one that
/// times out before anything began does not. Under MARS a caller undoing its
/// failed BEGIN needs this, as another session may have begun the active
/// transaction meanwhile. On the primary's path and a leased session's.
#[tokio::test]
async fn mock_mars_begin_failing_after_it_began_a_transaction_reports_it() {
    for leased in [false, true] {
        for (began, beside_active) in [(false, false), (true, false), (false, true)] {
            let (addr, registry, store, shutdown_tx, server_handle) =
                start_mars_server(SmpMockConfig::default()).await;
            let mut client = connect_client(mars_context(addr), addr)
                .await
                .expect("MARS connect");
            if beside_active {
                client
                    .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await
                    .unwrap();
            }
            registry.lock().await.register(
                if began {
                    mssql_mock_tds::TM_BEGIN_COMPLETION_DELAY_KEY
                } else {
                    mssql_mock_tds::TM_BEGIN_DELAY_KEY
                },
                QueryResponse::select_one().with_delay(Duration::from_secs(3)),
            );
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
            let case = format!("leased {leased}, began {began}, beside_active {beside_active}");
            assert!(
                matches!(result, Err(Error::TimeoutError(_))),
                "{case}: {result:?}"
            );
            assert_eq!(reported, began, "{case}");
            assert_eq!(
                client.has_active_transaction(),
                began || beside_active,
                "{case}"
            );
            assert!(!client.is_connection_dead(), "{case}");

            let _ = client.close_connection().await;
            let _ = shutdown_tx.send(());
            let _ = server_handle.await;
            assert_no_protocol_violations(&store).await;
        }
    }
}

/// A transaction call refused while a command runs reports that it began
/// nothing, not the transaction an earlier call began.
#[tokio::test]
async fn mock_mars_refused_transaction_call_reports_no_transaction_began() {
    let (addr, registry, store, shutdown_tx, server_handle) =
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
    assert_no_protocol_violations(&store).await;
}

/// A BEGIN outside a transaction while a request the application still holds
/// has output pending fails with SQL Server's error 3988 and begins nothing,
/// as measured on SQL Server 2025 (spec-ambiguities.md, MS-TDS 2.2.5.3.2):
/// only requests the application let go of are waited for.
#[tokio::test]
async fn mock_mars_begin_beside_a_held_pending_result_fails_with_3988() {
    let (addr, registry, store, shutdown_tx, server_handle) =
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
    assert_no_protocol_violations(&store).await;
}

/// A transaction request the server refuses because a held request still has
/// output pending (3988) keeps the INFO the server sent with the refusal, as
/// any failed transaction request does.
#[tokio::test]
async fn mock_mars_refused_transaction_request_keeps_its_info_messages() {
    let (addr, registry, store, shutdown_tx, server_handle) =
        start_mars_server(SmpMockConfig::default()).await;
    let rows: Vec<i32> = (0..100_000).collect();
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT BIG", int_rows_response("n", &rows));
        reg.register(
            mssql_mock_tds::TM_INFO_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_info_tokens(vec![
                mssql_mock_tds::InfoMessage::new(50001, 10, "on refused begin"),
            ]),
        );
    }
    let client = connect_client(mars_context(addr), addr)
        .await
        .expect("MARS connect");
    let mut held = client.create_request().unwrap();
    held.execute("SELECT BIG".to_string(), ()).await.unwrap();
    assert!(held.next_row().await.unwrap().is_some());

    let mut request = client.create_request().unwrap();
    let begin = request
        .begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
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
    let messages: Vec<_> = request
        .info_messages()
        .iter()
        .map(|info| info.message.clone())
        .collect();
    assert_eq!(messages, ["on refused begin"]);

    held.abandon_query(10).await.unwrap();
    drop((held, request));
    let mut client = client;
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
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
    assert_no_protocol_violations(&store).await;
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
    let fins = first_smp_details(&store).await.fins_on_active_requests;
    assert!(fins.is_empty(), "FIN on {fins:?}");

    drop((open, bulk));
    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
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
    let fins = first_smp_details(&store).await.fins_on_active_requests;
    assert!(fins.is_empty(), "FIN on {fins:?}");

    client.close_connection().await.unwrap();
    let _ = shutdown_tx.send(());
    let _ = server_handle.await;
    assert_no_protocol_violations(&store).await;
}

/// The wait for finished requests' responses counts against a transaction
/// request's own timeout, once: a request ends at the deadline its timeout set
/// when it was called, and one whose wait and response fit within it succeeds,
/// on the primary's path and on a leased session's.
#[tokio::test]
async fn mock_mars_transaction_request_timeout_covers_its_settlement_wait() {
    let tail = Duration::from_millis(1200);
    // After the 1.2 s wait, a COMMIT answered in 1.2 s overruns its 2 s timeout
    // and one answered in 300 ms fits.
    for leased in [false, true] {
        for (answer, fits) in [(tail, false), (Duration::from_millis(300), true)] {
            let (addr, registry, store, shutdown_tx, server_handle) =
                start_mars_server(delayed_tail(tail)).await;
            {
                let mut registry = registry.lock().await;
                registry.register("SELECT 1", int_rows_response("v", &[1]));
                registry.register(
                    mssql_mock_tds::TM_COMMIT_DELAY_KEY,
                    QueryResponse::select_one().with_delay(answer),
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

            let options = timeout_after(2);
            let started = std::time::Instant::now();
            let committed = match lease.as_mut() {
                Some(lease) => {
                    lease
                        .commit_transaction_with_options(None, None, options)
                        .await
                }
                None => client.commit_transaction_shared(None, options).await,
            };
            let elapsed = started.elapsed();
            let case = format!("leased {leased}, answered in {answer:?}");
            if fits {
                // Charged twice, the wait would leave the COMMIT no time.
                assert!(committed.is_ok(), "{case}: {committed:?}");
            } else {
                // With the timeout restarting after the wait, the COMMIT would
                // succeed; charged twice, it would time out as the wait ends.
                assert!(
                    matches!(committed, Err(Error::TimeoutError(_))),
                    "{case}: {committed:?}"
                );
                assert!(
                    elapsed >= Duration::from_millis(1900),
                    "{case}: {elapsed:?}"
                );
            }

            if let Some(lease) = lease {
                drop(lease);
            }
            drop(sibling);
            let _ = client.close_connection().await;
            let _ = shutdown_tx.send(());
            let _ = server_handle.await;
            assert_no_protocol_violations(&store).await;
        }
    }
}
