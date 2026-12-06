// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! End-to-end MARS tests for `mssql-rs` against `mssql-mock-tds`.

use std::time::Duration;

use futures_util::StreamExt;
use mssql_mock_tds::{
    ATTENTION_DELAY_KEY, ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row,
    SmpMockConfig, SqlDataType,
};
use mssql_rs::{
    AuthMethod, Client, Config, EncryptionLevel, RecyclingMethod, TdsManager,
    TransactionIsolationLevel,
};
use tokio::sync::oneshot;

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

#[tokio::test]
async fn mars_preserves_ordinary_sequential_queries() {
    let server = MockTdsServer::new("127.0.0.1:0").await.expect("bind");
    let addr = server.local_addr();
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
        tx.send(()).expect("shutdown mock server");
        handle
            .await
            .expect("join mock server")
            .expect("mock server exited cleanly");
    }
}
