// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! End-to-end MARS tests for `mssql-rs` against `mssql-mock-tds`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use mssql_mock_tds::{
    ATTENTION_DELAY_KEY, ColumnDefinition, ColumnValue, ConnectionStore, MockTdsServer,
    QueryRegistry, QueryResponse, ResultSetResponse, Row, SmpMockConfig, SqlDataType,
    TM_COMMIT_ERROR_KEY,
};
use mssql_rs::{
    AuthMethod, BulkLoadRow, Client, Config, EncryptionLevel, RecyclingMethod, TdsManager,
    TransactionIsolationLevel,
};
use mssql_tds::core::TdsResult;
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::message::bulk_load::StreamingBulkLoadWriter;
use tokio::sync::{Mutex, Notify, oneshot};

fn mars_config(addr: std::net::SocketAddr) -> Config {
    let mut cfg = Config::new();
    cfg.host(addr.ip().to_string())
        .port(addr.port())
        .database("master")
        .authentication(AuthMethod::sql_server("sa", "MockPassword123!"))
        .encryption(EncryptionLevel::Off)
        .trust_cert()
        .mars(true);
    cfg
}

fn int_rows(col: &str, values: &[i32]) -> QueryResponse {
    QueryResponse::new(
        vec![ColumnDefinition::new(col, SqlDataType::Int)],
        values
            .iter()
            .map(|&v| Row::new(vec![ColumnValue::Int(v)]))
            .collect(),
    )
}

async fn assert_no_protocol_violations(store: &Arc<Mutex<ConnectionStore>>) {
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
                            "SMP protocol violations on connection {id}: {:?}",
                            smp.protocol_violations
                        );
                    }
                }
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a mock connection is still open"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn mars_preserves_ordinary_sequential_queries() {
    let server = MockTdsServer::new("127.0.0.1:0").await.expect("bind");
    let addr = server.local_addr();
    let store = server.connection_store();
    server
        .query_registry()
        .lock()
        .await
        .register("SELECT seq", int_rows("seq", &[11, 12]));
    let (shutdown, rx) = oneshot::channel();
    let task = tokio::spawn(server.run_with_shutdown(rx));
    for enabled in [false, true] {
        let mut cfg = mars_config(addr);
        cfg.mars(enabled);
        let mut client = Client::connect(&cfg).await.expect("connect");
        assert_eq!(client.is_mars_enabled(), enabled);
        for _ in 0..2 {
            let mut rows = client.simple_query_streamed("SELECT seq");
            for expected in [11, 12] {
                let row = rows.next().await.expect("row").expect("fetch");
                assert_eq!(row.get::<i32, _>("seq"), Some(expected));
            }
            assert!(rows.next().await.is_none());
        }
    }
    assert_no_protocol_violations(&store).await;
    shutdown.send(()).expect("shutdown");
    task.await.expect("join server").expect("server");
}

#[tokio::test]
async fn mars_concurrent_interleaved_streams_and_shared_transaction() {
    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(SmpMockConfig::default());
    let addr = server.local_addr();
    let store = server.connection_store();
    let registry = server.query_registry();
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT A", int_rows("a", &[1, 2, 3]));
        reg.register("SELECT B", int_rows("b", &[10, 20, 30]));
    }
    let (tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move { server.run_with_shutdown(rx).await });

    let cfg = mars_config(addr);
    assert!(cfg.is_mars_enabled());
    assert!(cfg.to_client_context().mars_enabled);

    let client = Client::connect(&cfg).await.expect("MARS connect");
    assert!(client.is_mars_enabled());

    client
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted)
        .await
        .expect("begin shared txn");

    let mut r1 = client.request().expect("request 1");
    let mut r2 = client.request().expect("request 2");
    assert!(r1.has_active_transaction());
    assert!(r2.has_active_transaction());

    {
        let mut s1 = r1.simple_query_streamed("SELECT A");
        let mut s2 = r2.simple_query_streamed("SELECT B");

        let mut got1 = Vec::new();
        let mut got2 = Vec::new();
        for _ in 0..3 {
            let row1 = s1.next().await.expect("s1 item").expect("s1 ok");
            let row2 = s2.next().await.expect("s2 item").expect("s2 ok");
            got1.push(row1.get::<i32, _>("a").expect("int a"));
            got2.push(row2.get::<i32, _>("b").expect("int b"));
        }
        assert!(s1.next().await.is_none());
        assert!(s2.next().await.is_none());
        assert_eq!(got1, vec![1, 2, 3]);
        assert_eq!(got2, vec![10, 20, 30]);
    }

    r1.close().await.expect("close r1");
    r2.close().await.expect("close r2");
    client
        .commit_transaction_shared()
        .await
        .expect("commit shared txn");
    drop(r1);
    drop(r2);
    drop(client);
    assert_no_protocol_violations(&store).await;

    tx.send(()).expect("shutdown mock server");
    handle
        .await
        .expect("join mock server")
        .expect("mock server exited cleanly");
}

#[tokio::test]
async fn mars_deadpool_reset_and_ping_recycling() {
    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(SmpMockConfig::default());
    let addr = server.local_addr();
    let registry = server.query_registry();
    let store = server.connection_store();
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows("v", &[1]));
        reg.register(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
            QueryResponse::new(vec![], vec![]),
        );
    }
    let (tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move { server.run_with_shutdown(rx).await });

    // 1. Reset recycling pool
    let pool = TdsManager::create_pool(mars_config(addr), 1).expect("build reset pool");
    {
        let conn = Box::pin(pool.get()).await.expect("checkout 1");
        assert!(conn.is_mars_enabled());
        let mut req = conn.request().expect("req 1");
        let rows = req
            .simple_query("SELECT 1")
            .await
            .expect("query 1")
            .into_first_result();
        assert_eq!(rows.len(), 1);
    }
    {
        // Second checkout recycles the same physical MARS connection via RESETCONNECTION.
        let conn = Box::pin(pool.get()).await.expect("checkout 2");
        let mut req = conn.request().expect("req 2");
        let rows = req
            .simple_query("SELECT 1")
            .await
            .expect("query 2")
            .into_first_result();
        assert_eq!(rows.len(), 1);
    }
    drop(pool);

    // 2. Ping recycling pool
    let ping_mgr = TdsManager::new(mars_config(addr)).with_recycling_method(RecyclingMethod::Ping);
    let ping_pool = mssql_rs::Pool::builder(ping_mgr)
        .max_size(1)
        .build()
        .expect("build ping pool");
    {
        let conn = Box::pin(ping_pool.get()).await.expect("ping checkout 1");
        let mut req = conn.request().expect("ping req 1");
        let _ = req.simple_query("SELECT 1").await.expect("ping query 1");
    }
    {
        let conn = Box::pin(ping_pool.get()).await.expect("ping checkout 2");
        let mut req = conn.request().expect("ping req 2");
        let _ = req.simple_query("SELECT 1").await.expect("ping query 2");
    }
    drop(ping_pool);

    {
        // The carrier's packet is recorded before its response is sent.
        let guard = store.lock().await;
        let &first_id = guard.all().keys().next().expect("reset pool connection");
        let smp = guard.smp_details(first_id).expect("smp details");
        assert!(smp.mars_negotiated);
        assert_eq!(smp.reset_connection_count, 1);
    }
    assert_no_protocol_violations(&store).await;

    tx.send(()).expect("shutdown mock server");
    handle
        .await
        .expect("join mock server")
        .expect("mock server exited cleanly");
}

/// A borrower that drops a request mid-result leaves its session settling in
/// the background (ATTENTION, then a delayed DONE_ATTN). Both recycling methods
/// wait for that and keep the connection rather than discarding it.
#[tokio::test]
async fn mars_pool_keeps_a_connection_whose_dropped_request_is_settling() {
    for (method, label) in [
        (RecyclingMethod::Reset, "reset"),
        (RecyclingMethod::Ping, "ping"),
    ] {
        let server = MockTdsServer::new("127.0.0.1:0")
            .await
            .expect("bind mock server")
            .with_smp_config(SmpMockConfig::default());
        let addr = server.local_addr();
        let store = server.connection_store();
        {
            let registry = server.query_registry();
            let mut reg = registry.lock().await;
            let values: Vec<i32> = (0..100_000).collect();
            reg.register("SELECT BIG", int_rows("v", &values));
            reg.register("SELECT 1", int_rows("v", &[1]));
            reg.register(
                "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
                QueryResponse::new(vec![], vec![]),
            );
            reg.register(
                ATTENTION_DELAY_KEY,
                QueryResponse::select_one().with_delay(Duration::from_millis(500)),
            );
        }
        let (tx, rx) = oneshot::channel();
        let handle = tokio::spawn(async move { server.run_with_shutdown(rx).await });

        let manager = TdsManager::new(mars_config(addr)).with_recycling_method(method);
        let pool = mssql_rs::Pool::builder(manager)
            .max_size(1)
            .build()
            .expect("build pool");
        {
            let conn = Box::pin(pool.get()).await.expect("checkout 1");
            let mut req = conn.request().expect("request 1");
            let mut rows = req.simple_query_streamed("SELECT BIG");
            rows.next().await.expect("row").expect("fetch");
        }
        {
            let conn = Box::pin(pool.get()).await.expect("checkout 2");
            let mut req = conn.request().expect("request 2");
            let rows = req
                .simple_query("SELECT 1")
                .await
                .expect("query 2")
                .into_first_result();
            assert_eq!(rows.len(), 1, "{label}");
        }
        drop(pool);
        assert_eq!(store.lock().await.count(), 1, "{label}: connection kept");
        assert_no_protocol_violations(&store).await;

        tx.send(()).expect("shutdown mock server");
        handle
            .await
            .expect("join mock server")
            .expect("mock server exited cleanly");
    }
}

/// Only this client can finish a stream it dropped between rows, so ping
/// reports it at once instead of waiting for the connection to become idle.
#[tokio::test]
async fn mars_ping_reports_an_unfinished_stream_without_waiting() {
    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(SmpMockConfig::default());
    let addr = server.local_addr();
    let store = server.connection_store();
    server
        .query_registry()
        .lock()
        .await
        .register("SELECT A", int_rows("a", &[1, 2, 3]));
    let (tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move { server.run_with_shutdown(rx).await });

    let mut client = Client::connect(&mars_config(addr))
        .await
        .expect("MARS connect");
    {
        let mut rows = client.simple_query_streamed("SELECT A");
        rows.next().await.expect("row").expect("fetch");
    }
    let pinged = tokio::time::timeout(Duration::from_secs(5), client.ping())
        .await
        .expect("ping returns without waiting");
    assert!(
        matches!(
            &pinged,
            Err(mssql_rs::Error::Tds(mssql_tds::error::Error::UsageError(_)))
        ),
        "{pinged:?}"
    );
    drop(client);
    assert_no_protocol_violations(&store).await;

    tx.send(()).expect("shutdown mock server");
    handle
        .await
        .expect("join mock server")
        .expect("mock server exited cleanly");
}

#[tokio::test]
async fn mars_request_interrupted_mid_operation_is_not_reused() {
    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(SmpMockConfig::default());
    let addr = server.local_addr();
    let store = server.connection_store();
    {
        let registry = server.query_registry();
        let mut reg = registry.lock().await;
        reg.register(
            "SELECT SLOW",
            int_rows("s", &[1]).with_delay(Duration::from_secs(5)),
        );
        reg.register("SELECT A", int_rows("a", &[1, 2, 3]));
        // The abandoned response may have changed the environment, so the next
        // request admitted alone asks the server for it.
        reg.register(
            "SELECT DB_NAME(), @@LANGUAGE, CAST(NULL AS varchar(1))",
            QueryResponse::new(
                vec![
                    ColumnDefinition::new("", SqlDataType::NVarChar),
                    ColumnDefinition::new("", SqlDataType::NVarChar),
                    ColumnDefinition::new("", SqlDataType::NVarChar),
                ],
                vec![Row::new(vec![
                    ColumnValue::NVarChar("master".to_string()),
                    ColumnValue::NVarChar("us_english".to_string()),
                    ColumnValue::NVarChar(String::new()),
                ])],
            ),
        );
    }
    let (tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move { server.run_with_shutdown(rx).await });

    let client = Client::connect(&mars_config(addr))
        .await
        .expect("MARS connect");
    let mut request = client.request().expect("request");
    let interrupted = tokio::time::timeout(
        Duration::from_millis(200),
        request.simple_query("SELECT SLOW"),
    )
    .await;
    assert!(interrupted.is_err(), "the response is still pending");

    // Reusing it would drain or misread the abandoned response.
    let reused = request.simple_query("SELECT A").await;
    assert!(
        matches!(&reused, Err(mssql_rs::Error::Tds(mssql_tds::error::Error::UsageError(msg))) if msg.contains("interrupted")),
        "an interrupted request is not reused: {:?}",
        reused.as_ref().err()
    );
    assert!(!client.is_connection_dead());

    // The connection and a new request are unaffected.
    drop(request);
    let mut sibling = client.request().expect("new request");
    let rows = sibling
        .simple_query("SELECT A")
        .await
        .expect("query on a new request")
        .into_first_result();
    assert_eq!(rows.len(), 3);
    drop(sibling);
    drop(client);
    assert_no_protocol_violations(&store).await;

    tx.send(()).expect("shutdown mock server");
    handle
        .await
        .expect("join mock server")
        .expect("mock server exited cleanly");
}

/// Committing right after a stream on another request read to its end waits
/// for that response to end server-side: its final DONE can arrive before the
/// packet that ends its message, and SQL Server refuses COMMIT with error 3981
/// while it still owes that packet (spec-ambiguities.md, MS-TDS 2.2.5.3.2).
#[tokio::test]
async fn mars_commit_waits_for_a_finished_streams_response_end() {
    for close in [true, false] {
        let server = MockTdsServer::new("127.0.0.1:0")
            .await
            .expect("bind mock server")
            .with_smp_config(SmpMockConfig {
                empty_eom_after_response: true,
                empty_eom_delay: Some(Duration::from_millis(200)),
                ..Default::default()
            });
        let addr = server.local_addr();
        let store = server.connection_store();
        server
            .query_registry()
            .lock()
            .await
            .register("SELECT A", int_rows("a", &[1, 2]));
        let (tx, rx) = oneshot::channel();
        let handle = tokio::spawn(async move { server.run_with_shutdown(rx).await });

        let client = Client::connect(&mars_config(addr))
            .await
            .expect("MARS connect");
        client
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted)
            .await
            .expect("begin shared txn");
        let mut request = client.request().expect("request");
        {
            let mut rows = request.simple_query_streamed("SELECT A");
            let mut got = Vec::new();
            while let Some(row) = rows.next().await {
                got.push(row.expect("row").get::<i32, _>("a").expect("int a"));
            }
            assert_eq!(got, vec![1, 2]);
        }
        if close {
            request.close().await.expect("close");
        }
        let committed = client.commit_transaction_shared().await;
        assert!(committed.is_ok(), "close {close}: {committed:?}");

        drop(request);
        drop(client);
        assert_no_protocol_violations(&store).await;
        tx.send(()).expect("shutdown mock server");
        handle
            .await
            .expect("join mock server")
            .expect("mock server exited cleanly");
    }
}

/// The batch a bulk copy sends to read `dbo.t`'s destination metadata
/// (`mssql-tds` `metadata_retriever.rs`, `build_table_metadata_query`).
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

/// Answers `dbo.t`'s metadata lookup: `@@TRANCOUNT` 0, then one `INT` column
/// `id`, which has no collation.
async fn register_dbo_t(registry: &Mutex<QueryRegistry>) {
    registry.lock().await.register_result_sets(
        DBO_T_METADATA_QUERY,
        vec![
            ResultSetResponse::new(int_rows("", &[0]), Vec::new()),
            ResultSetResponse::new(int_rows("id", &[]), Vec::new()),
            ResultSetResponse::new(int_rows("colid", &[]), Vec::new()),
        ],
    );
}

/// A one-column `INT` bulk row. A held row signals once it is being written and
/// never finishes, keeping its batch's transaction open.
struct IntRow<'a> {
    held: Option<&'a Notify>,
}

#[async_trait]
impl BulkLoadRow for IntRow<'_> {
    async fn write_to_packet(
        &self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        column_index: &mut usize,
    ) -> TdsResult<()> {
        if let Some(entered) = self.held {
            entered.notify_one();
            return std::future::pending().await;
        }
        writer
            .write_column_value(*column_index, &ColumnValues::Int(1))
            .await?;
        *column_index += 1;
        Ok(())
    }
}

async fn copy_one_row_in_a_transaction(
    client: &mut Client,
    held: Option<&Notify>,
) -> mssql_rs::Result<()> {
    client
        .bulk_insert("dbo.t")
        .use_internal_transaction(true)
        .send([IntRow { held }])
        .await
        .map(drop)
}

/// Packet types of the requests whose `ALL_HEADERS` carried a transaction
/// descriptor other than 0 (`MS-TDS 2.2.5.3.2`), in arrival order.
async fn requests_in_a_transaction(store: &Mutex<ConnectionStore>) -> Vec<u8> {
    let store = store.lock().await;
    let &conn_id = store.all().keys().next().expect("stored connection");
    store
        .smp_details(conn_id)
        .expect("SMP details")
        .tds_packets
        .iter()
        .filter(|p| p.transaction_descriptor.is_some_and(|(d, _)| d != 0))
        .map(|p| p.packet_type)
        .collect()
}

/// A bulk insert's internal transaction is connection-wide under MARS. Dropping
/// its `send` once the batch's transaction is open retires the connection, so
/// no later request runs inside a transaction no one will finish.
#[tokio::test]
async fn mars_dropped_bulk_insert_retires_the_connection_its_transaction_holds() {
    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(SmpMockConfig::default());
    let addr = server.local_addr();
    let store = server.connection_store();
    register_dbo_t(&server.query_registry()).await;
    let (tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move { server.run_with_shutdown(rx).await });

    let mut client = Client::connect(&mars_config(addr))
        .await
        .expect("MARS connect");
    let entered = Notify::new();
    let finished = tokio::select! {
        copied = copy_one_row_in_a_transaction(&mut client, Some(&entered)) => Some(copied),
        () = entered.notified() => None,
    };
    assert!(finished.is_none(), "the row is held: {finished:?}");

    let next = client.request().map(drop);
    assert!(
        matches!(
            &next,
            Err(mssql_rs::Error::Tds(
                mssql_tds::error::Error::ConnectionClosed(_)
            ))
        ),
        "{next:?}"
    );
    assert!(client.is_connection_dead());
    assert_eq!(
        requests_in_a_transaction(&store).await,
        [0x01],
        "the INSERT BULK ran in the batch's transaction, and nothing after it"
    );

    drop(client);
    assert_no_protocol_violations(&store).await;
    tx.send(()).expect("shutdown mock server");
    handle
        .await
        .expect("join mock server")
        .expect("mock server exited cleanly");
}

/// A batch that commits ends its claim on the connection, and the next request
/// runs outside any transaction. A batch whose COMMIT fails without ending the
/// transaction returns with it open: `send` completes, so mssql-rs marks
/// nothing, and no rollback is sent without an operation deadline. The claim
/// then retires the connection rather than let the next request run inside it.
#[tokio::test]
async fn mars_bulk_insert_returning_with_its_transaction_open_retires_the_connection() {
    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(SmpMockConfig::default());
    let addr = server.local_addr();
    let store = server.connection_store();
    let registry = server.query_registry();
    register_dbo_t(&registry).await;
    registry
        .lock()
        .await
        .register("SELECT 1", int_rows("v", &[1]));
    let (tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move { server.run_with_shutdown(rx).await });

    let mut client = Client::connect(&mars_config(addr))
        .await
        .expect("MARS connect");
    copy_one_row_in_a_transaction(&mut client, None)
        .await
        .expect("a batch that commits");
    let rows = client
        .request()
        .expect("a committed batch keeps the connection")
        .simple_query("SELECT 1")
        .await
        .expect("the next request runs")
        .into_first_result();
    assert_eq!(rows.len(), 1);

    registry.lock().await.register(
        TM_COMMIT_ERROR_KEY,
        QueryResponse::new(Vec::new(), Vec::new()),
    );
    let copied = copy_one_row_in_a_transaction(&mut client, None).await;
    assert!(
        matches!(
            &copied,
            Err(mssql_rs::Error::Tds(mssql_tds::error::Error::SqlServerError { diagnostics }))
                if diagnostics.errors.iter().any(|e| e.number == 3902)
        ),
        "{copied:?}"
    );
    let ran = match client.request() {
        Ok(mut next) => next.simple_query("SELECT 1").await.map(drop),
        Err(error) => Err(error),
    };
    let in_a_transaction = requests_in_a_transaction(&store).await;
    assert!(
        matches!(
            &ran,
            Err(mssql_rs::Error::Tds(
                mssql_tds::error::Error::ConnectionClosed(_)
            ))
        ),
        "{ran:?}; requests in a transaction: {in_a_transaction:02x?}"
    );
    assert!(client.is_connection_dead());
    assert_eq!(
        in_a_transaction,
        [0x01, 0x0E, 0x01, 0x0E],
        "only each batch's INSERT BULK and COMMIT ran in its transaction"
    );

    drop(client);
    assert_no_protocol_violations(&store).await;
    tx.send(()).expect("shutdown mock server");
    handle
        .await
        .expect("join mock server")
        .expect("mock server exited cleanly");
}

/// A connection that broke while idle is recovered by the next request that
/// needs it, and every other request created before the recovery is revoked:
/// it fails with `UsageError` while the connection is healthy, and a new
/// `Request` runs.
#[tokio::test]
async fn mars_request_revoked_by_a_siblings_recovery_gives_way_to_a_new_one() {
    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(SmpMockConfig::default());
    let addr = server.local_addr();
    let store = server.connection_store();
    {
        let registry = server.query_registry();
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", int_rows("v", &[1]));
        reg.set_session_recovery(true);
    }
    let (tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move { server.run_with_shutdown(rx).await });

    let mut cfg = mars_config(addr);
    cfg.connect_retry_count(1).connect_retry_interval(1);
    let mut client = Client::connect(&cfg).await.expect("MARS connect");
    client.simple_query("SELECT 1").await.expect("warm");
    client.inner_mut().abort_mars_transport();
    assert!(client.inner_mut().mars_awaits_recovery());

    let mut recovering = client.request().expect("request");
    let mut revoked = client.request().expect("request");
    let rows = recovering
        .simple_query("SELECT 1")
        .await
        .expect("the first request recovers the connection")
        .into_first_result();
    assert_eq!(rows.len(), 1);

    let refused = revoked.simple_query("SELECT 1").await.map(drop);
    assert!(
        matches!(
            &refused,
            Err(mssql_rs::Error::Tds(mssql_tds::error::Error::UsageError(_)))
        ),
        "{refused:?}"
    );
    assert!(!revoked.is_connection_dead());
    assert!(!client.is_connection_dead());

    let rows = client
        .request()
        .expect("a new request")
        .simple_query("SELECT 1")
        .await
        .expect("a new request runs")
        .into_first_result();
    assert_eq!(rows.len(), 1);

    drop(recovering);
    drop(revoked);
    drop(client);
    assert_no_protocol_violations(&store).await;
    tx.send(()).expect("shutdown mock server");
    handle
        .await
        .expect("join mock server")
        .expect("mock server exited cleanly");
}
