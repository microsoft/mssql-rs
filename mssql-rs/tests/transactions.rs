// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

pub mod common;

use std::{future::Future, task::Poll, time::Duration};

use futures_util::{StreamExt, poll};
use mssql_mock_tds::{
    MockTdsServer, QueryResponse, TM_BEGIN_DELAY_KEY, TM_COMMIT_DELAY_KEY, TM_ROLLBACK_DELAY_KEY,
};
use mssql_rs::{AuthMethod, Client, Config, EncryptionLevel, Error, IsolationLevel, Result};
use mssql_tds::error::Error as TdsError;
use tokio::{sync::oneshot, time::timeout};

async fn scalar(client: &mut Client, sql: &str) -> i32 {
    let rows = client
        .simple_query(sql)
        .await
        .expect("scalar query failed")
        .into_first_result();
    assert_eq!(rows.len(), 1, "{sql}");
    rows.first()
        .and_then(|row| row.get::<i32, _>(0usize))
        .expect("expected one non-NULL int")
}

async fn leave_unread_rows(client: &mut Client) {
    let mut stream = client.simple_query_streamed("SELECT 1 AS n UNION ALL SELECT 2 ORDER BY n");
    assert_eq!(
        stream
            .next()
            .await
            .expect("first row")
            .expect("row query")
            .get::<i32, _>("n"),
        Some(1)
    );
}

#[tokio::test]
async fn live_transactions_drain_unread_rows_and_preserve_only_committed_work() {
    let mut client = Client::connect(&common::live_config_or_exit())
        .await
        .expect("connect to SQL Server");
    client
        .execute("CREATE TABLE #transactions (n int NOT NULL)", &[])
        .await
        .expect("create temp table");

    leave_unread_rows(&mut client).await;
    client.begin_transaction().await.expect("begin");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client
        .execute("INSERT #transactions VALUES (11)", &[])
        .await
        .expect("insert to commit");
    leave_unread_rows(&mut client).await;
    client.commit_transaction().await.expect("commit");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
    assert_eq!(scalar(&mut client, "SELECT n FROM #transactions").await, 11);

    leave_unread_rows(&mut client).await;
    client
        .begin_transaction_with_isolation(IsolationLevel::ReadCommitted)
        .await
        .expect("begin with isolation");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client
        .execute("INSERT #transactions VALUES (22)", &[])
        .await
        .expect("insert to roll back");
    assert_eq!(
        scalar(&mut client, "SELECT COUNT(*) FROM #transactions").await,
        2
    );
    leave_unread_rows(&mut client).await;
    client.rollback_transaction().await.expect("rollback");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
    assert_eq!(scalar(&mut client, "SELECT n FROM #transactions").await, 11);
}

#[tokio::test]
async fn live_effective_transaction_isolation() {
    let mut client = Client::connect(&common::live_config_or_exit())
        .await
        .expect("connect to SQL Server");
    const ISOLATION: &str = "SELECT CAST(transaction_isolation_level AS int) FROM sys.dm_exec_sessions WHERE session_id = @@SPID";
    client
        .execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ", &[])
        .await
        .expect("set nondefault session isolation");
    assert_eq!(scalar(&mut client, ISOLATION).await, 3);

    client
        .begin_transaction()
        .await
        .expect("begin using current isolation");
    assert_eq!(scalar(&mut client, ISOLATION).await, 3);
    client.commit_transaction().await.expect("commit");
    assert_eq!(scalar(&mut client, ISOLATION).await, 3);

    client
        .begin_transaction_with_isolation(IsolationLevel::Serializable)
        .await
        .expect("begin serializable");
    assert_eq!(scalar(&mut client, ISOLATION).await, 4);
    client
        .commit_transaction()
        .await
        .expect("commit serializable");
    assert_eq!(scalar(&mut client, ISOLATION).await, 4);

    client
        .begin_transaction_with_isolation(IsolationLevel::ReadUncommitted)
        .await
        .expect("begin read uncommitted");
    assert_eq!(scalar(&mut client, ISOLATION).await, 1);
    client
        .rollback_transaction()
        .await
        .expect("rollback read uncommitted");
    assert_eq!(scalar(&mut client, ISOLATION).await, 1);
}

fn assert_sql_error(result: Result<()>, number: u32) {
    let error = result.expect_err("expected SQL Server error");
    assert!(
        matches!(&error, Error::Tds(TdsError::SqlServerError { diagnostics })
            if diagnostics.errors.first().map(|error| error.number) == Some(number)),
        "expected SQL Server error {number}, got {error:?}"
    );
}

#[tokio::test]
async fn live_invalid_completion_keeps_the_session_usable() {
    let mut client = Client::connect(&common::live_config_or_exit())
        .await
        .expect("connect to SQL Server");
    let session = scalar(&mut client, "SELECT CAST(@@SPID AS int)").await;
    assert_sql_error(client.commit_transaction().await, 3902);
    assert!(!client.is_connection_dead());
    assert_eq!(
        scalar(&mut client, "SELECT CAST(@@SPID AS int)").await,
        session
    );
    assert_sql_error(client.rollback_transaction().await, 3903);
    assert!(!client.is_connection_dead());
    assert_eq!(
        scalar(&mut client, "SELECT CAST(@@SPID AS int)").await,
        session
    );
}

async fn leave_unread_error(client: &mut Client) {
    let mut rows = client.simple_query_streamed("SELECT 1 AS n; THROW 50001, 'unread error', 1;");
    assert_eq!(
        rows.next()
            .await
            .expect("first row")
            .expect("query")
            .get::<i32, _>("n"),
        Some(1)
    );
}

#[tokio::test]
async fn live_drain_error_leaves_transaction_state_unchanged() {
    let mut client = Client::connect(&common::live_config_or_exit())
        .await
        .expect("connect to SQL Server");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
    leave_unread_error(&mut client).await;
    assert_sql_error(client.begin_transaction().await, 50001);
    assert!(!client.is_connection_dead());
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);

    leave_unread_error(&mut client).await;
    assert_sql_error(
        client
            .begin_transaction_with_isolation(IsolationLevel::ReadCommitted)
            .await,
        50001,
    );
    assert!(!client.is_connection_dead());
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);

    client.begin_transaction().await.expect("begin");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    leave_unread_error(&mut client).await;
    assert_sql_error(client.commit_transaction().await, 50001);
    assert!(!client.is_connection_dead());
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);

    leave_unread_error(&mut client).await;
    assert_sql_error(client.rollback_transaction().await, 50001);
    assert!(!client.is_connection_dead());
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);

    leave_unread_error(&mut client).await;
    assert_sql_error(client.save_transaction("sp").await, 50001);
    assert!(!client.is_connection_dead());
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    assert_sql_error(
        client
            .simple_query("ROLLBACK TRANSACTION sp")
            .await
            .map(|_| ()),
        6401,
    );

    client
        .execute("CREATE TABLE #after_savepoint (n int NOT NULL)", &[])
        .await
        .expect("create before savepoint");
    client.save_transaction("sp").await.expect("save");
    client
        .execute("INSERT #after_savepoint VALUES (1)", &[])
        .await
        .expect("insert after savepoint");
    leave_unread_error(&mut client).await;
    assert_sql_error(client.rollback_to_savepoint("sp").await, 50001);
    assert!(!client.is_connection_dead());
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    assert_eq!(
        scalar(&mut client, "SELECT COUNT(*) FROM #after_savepoint").await,
        1
    );
    client
        .rollback_to_savepoint("sp")
        .await
        .expect("rollback to savepoint after drain error");
    assert_eq!(
        scalar(&mut client, "SELECT COUNT(*) FROM #after_savepoint").await,
        0
    );

    client
        .rollback_transaction()
        .await
        .expect("rollback after drain error");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
}

#[tokio::test]
async fn live_nested_transactions_follow_sql_server_counts() {
    let mut client = Client::connect(&common::live_config_or_exit())
        .await
        .expect("connect to SQL Server");
    client
        .execute("CREATE TABLE #nested_transactions (n int NOT NULL)", &[])
        .await
        .expect("create temp table before starting the transaction");
    client.begin_transaction().await.expect("begin outer");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client
        .execute("INSERT #nested_transactions VALUES (11)", &[])
        .await
        .expect("write in outer transaction");
    client.begin_transaction().await.expect("begin inner");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 2);
    client
        .execute("INSERT #nested_transactions VALUES (22)", &[])
        .await
        .expect("write in inner transaction");
    client.commit_transaction().await.expect("commit inner");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    assert_eq!(
        scalar(&mut client, "SELECT SUM(n) FROM #nested_transactions").await,
        33
    );
    client
        .rollback_transaction()
        .await
        .expect("roll back outer");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
    assert_eq!(
        scalar(&mut client, "SELECT COUNT(*) FROM #nested_transactions").await,
        0
    );

    client.begin_transaction().await.expect("begin outer again");
    client.begin_transaction().await.expect("begin inner again");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 2);
    client
        .rollback_transaction()
        .await
        .expect("roll back all levels");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
}

async fn assert_known_dead(future: impl Future<Output = Result<()>>) {
    assert!(matches!(
        poll!(std::pin::pin!(future)),
        Poll::Ready(Err(Error::Tds(TdsError::ConnectionClosed(_))))
    ));
}

#[tokio::test]
async fn dropping_in_flight_transaction_requests_retires_the_session() {
    // MS-TDS 2.2.6.9: begin (5), commit (7), rollback (8); completion flags are zero.
    for (key, request) in [
        (TM_BEGIN_DELAY_KEY, (5, None)),
        (TM_COMMIT_DELAY_KEY, (7, Some(0))),
        (TM_ROLLBACK_DELAY_KEY, (8, Some(0))),
    ] {
        let server = MockTdsServer::new("127.0.0.1:0").await.expect("bind mock");
        let addr = server.local_addr();
        let store = server.connection_store();
        server.query_registry().lock().await.register(
            key,
            QueryResponse::new(vec![], vec![]).with_delay(Duration::from_secs(60)),
        );
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_task = tokio::spawn(server.run_with_shutdown(shutdown_rx));
        let mut config = Config::new();
        config
            .host(addr.ip().to_string())
            .port(addr.port())
            .encryption(EncryptionLevel::Off)
            .authentication(AuthMethod::sql_server("sa", "mock test password"));
        let mut client = Client::connect(&config).await.expect("connect to mock");
        let mut expected = vec![(5, None)];
        if key != TM_BEGIN_DELAY_KEY {
            client
                .begin_transaction()
                .await
                .expect("begin for completion");
            expected.push(request);
        }

        let early_result = timeout(Duration::from_secs(10), async {
            tokio::select! {
                result = async {
                    match key {
                        TM_BEGIN_DELAY_KEY => client.begin_transaction().await,
                        TM_COMMIT_DELAY_KEY => client.commit_transaction().await,
                        _ => client.rollback_transaction().await,
                    }
                } => Some(result),
                () = async {
                    loop {
                        if store.lock().await.all().values().any(|conn| conn.transaction_manager_requests == expected) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                } => None,
            }
        })
        .await
        .expect("mock must receive the transaction request before dropping its future");
        assert!(
            early_result.is_none(),
            "unexpected completion: {early_result:?}"
        );

        assert!(client.is_connection_dead(), "{key}");
        assert_known_dead(client.begin_transaction()).await;
        assert_known_dead(client.commit_transaction()).await;
        assert_known_dead(client.rollback_transaction()).await;
        drop(client);
        shutdown_tx.send(()).expect("stop mock");
        server_task.await.expect("join mock").expect("mock server");
        let store = store.lock().await;
        assert_eq!(store.all().len(), 1, "must not reconnect");
        let conn = store.all().values().next().expect("connected client");
        assert_eq!(conn.transaction_manager_requests, expected);
    }
}

async fn count(client: &mut Client) -> i32 {
    scalar(client, "SELECT COUNT(*) FROM #savepoints").await
}

async fn savepoint_client() -> Client {
    let mut client = Client::connect(&common::live_config_or_exit())
        .await
        .expect("connect to SQL Server");
    client
        .execute("CREATE TABLE #savepoints (n int NOT NULL)", &[])
        .await
        .expect("create temp table");
    client
}

fn assert_usage_error(result: Result<()>) {
    assert!(
        matches!(result, Err(Error::Tds(TdsError::UsageError(_)))),
        "expected usage error, got {result:?}"
    );
}

#[tokio::test]
async fn live_partial_rollback_keeps_the_transaction_open() {
    for finish_with_commit in [true, false] {
        let mut client = savepoint_client().await;
        let name = "a]b'c\"[d ;--";
        client.begin_transaction().await.expect("begin");
        insert(&mut client, 1).await;
        leave_unread_rows(&mut client).await;
        client.save_transaction(name).await.expect("save");
        insert(&mut client, 2).await;
        leave_unread_rows(&mut client).await;
        client
            .rollback_to_savepoint(name)
            .await
            .expect("rollback to savepoint");
        assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
        assert_eq!(
            scalar(&mut client, "SELECT SUM(n) FROM #savepoints").await,
            1
        );

        insert(&mut client, 3).await;
        if finish_with_commit {
            client.commit_transaction().await.expect("commit");
            assert_eq!(
                scalar(&mut client, "SELECT SUM(n) FROM #savepoints").await,
                4
            );
        } else {
            client.rollback_transaction().await.expect("full rollback");
            assert_eq!(count(&mut client).await, 0);
        }
        assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
    }
}

#[tokio::test]
async fn live_duplicate_savepoint_names_roll_back_to_the_latest() {
    let mut client = savepoint_client().await;
    client.begin_transaction().await.expect("begin");
    client.save_transaction("sp").await.expect("first save");
    insert(&mut client, 1).await;
    client.save_transaction("sp").await.expect("second save");
    insert(&mut client, 2).await;
    client.rollback_to_savepoint("sp").await.expect("rollback");
    assert_eq!(
        scalar(&mut client, "SELECT SUM(n) FROM #savepoints").await,
        1
    );
    client.rollback_transaction().await.expect("cleanup");
}

#[tokio::test]
async fn live_rolling_back_to_a_savepoint_consumes_it() {
    let mut client = savepoint_client().await;
    let sum = "SELECT ISNULL(SUM(n), 0) FROM #savepoints";
    client.begin_transaction().await.expect("begin");
    insert(&mut client, 1).await;
    client.save_transaction("sp").await.expect("first save");
    insert(&mut client, 2).await;
    client.save_transaction("later").await.expect("later save");
    client.save_transaction("sp").await.expect("second save");
    insert(&mut client, 4).await;

    client.rollback_to_savepoint("sp").await.expect("to latest");
    assert_eq!(scalar(&mut client, sum).await, 3);
    insert(&mut client, 8).await;
    client
        .rollback_to_savepoint("sp")
        .await
        .expect("to earlier");
    assert_eq!(scalar(&mut client, sum).await, 1);
    assert_sql_error(client.rollback_to_savepoint("later").await, 6401);
    assert_sql_error(client.rollback_to_savepoint("sp").await, 6401);

    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client.commit_transaction().await.expect("commit");
    assert_eq!(scalar(&mut client, sum).await, 1);
}

#[tokio::test]
async fn live_unknown_savepoint_under_xact_abort_ends_the_transaction() {
    let mut client = savepoint_client().await;
    client
        .simple_query("SET XACT_ABORT ON")
        .await
        .expect("XACT_ABORT ON");
    client.begin_transaction().await.expect("begin");
    insert(&mut client, 1).await;
    client.save_transaction("sp").await.expect("save");

    assert_sql_error(client.rollback_to_savepoint("unknown").await, 6401);

    assert!(!client.is_connection_dead());
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
    assert_eq!(count(&mut client).await, 0);
    assert_sql_error(client.commit_transaction().await, 3902);
}

#[tokio::test]
async fn live_invalid_savepoint_requests_keep_the_session_usable() {
    let mut client = savepoint_client().await;
    let session = scalar(&mut client, "SELECT CAST(@@SPID AS int)").await;
    assert_sql_error(client.save_transaction("sp").await, 628);
    assert_sql_error(client.rollback_to_savepoint("sp").await, 3903);
    assert!(!client.is_connection_dead());

    client.begin_transaction().await.expect("begin");
    insert(&mut client, 1).await;
    assert_sql_error(client.rollback_to_savepoint("unknown").await, 6401);
    assert_usage_error(client.rollback_to_savepoint("").await);
    assert_usage_error(client.save_transaction("x".repeat(33)).await);
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client.commit_transaction().await.expect("commit");
    assert_eq!(count(&mut client).await, 1);
    assert_eq!(
        scalar(&mut client, "SELECT CAST(@@SPID AS int)").await,
        session
    );
}

async fn rollback_to_savepoint_in_sql(client: &mut Client, name: &str) {
    client
        .simple_query(&format!("ROLLBACK TRANSACTION {name}"))
        .await
        .expect("T-SQL rollback to savepoint");
}

async fn insert(client: &mut Client, n: i32) {
    client
        .execute(&format!("INSERT #savepoints VALUES ({n})"), &[])
        .await
        .expect("insert");
}

#[tokio::test]
async fn live_savepoints_work_in_each_transaction_kind() {
    let mut client = savepoint_client().await;
    let longest = "x".repeat(32);

    client.begin_transaction().await.expect("begin");
    insert(&mut client, 1).await;
    client
        .save_transaction(longest.as_str())
        .await
        .expect("save a 32-unit name");
    insert(&mut client, 2).await;
    client
        .rollback_to_savepoint(longest.as_str())
        .await
        .expect("roll back to a 32-unit name");
    assert_eq!(count(&mut client).await, 1);
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client.commit_transaction().await.expect("commit");

    client.begin_transaction().await.expect("outer begin");
    client.begin_transaction().await.expect("inner begin");
    insert(&mut client, 3).await;
    client
        .save_transaction("nested")
        .await
        .expect("nested save");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 2);
    insert(&mut client, 4).await;
    client
        .rollback_to_savepoint("nested")
        .await
        .expect("nested rollback to savepoint");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 2);
    client.commit_transaction().await.expect("inner commit");
    client.commit_transaction().await.expect("outer commit");
    assert_eq!(count(&mut client).await, 2);

    client
        .simple_query("BEGIN TRANSACTION")
        .await
        .expect("T-SQL begin");
    insert(&mut client, 5).await;
    client
        .save_transaction("tsql")
        .await
        .expect("save in T-SQL transaction");
    insert(&mut client, 6).await;
    rollback_to_savepoint_in_sql(&mut client, "tsql").await;
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client
        .commit_transaction()
        .await
        .expect("commit T-SQL transaction");
    assert_eq!(count(&mut client).await, 3);

    client
        .simple_query("SET IMPLICIT_TRANSACTIONS ON")
        .await
        .expect("implicit transactions on");
    insert(&mut client, 7).await;
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client
        .save_transaction("implicit")
        .await
        .expect("save in implicit transaction");
    insert(&mut client, 8).await;
    client
        .rollback_to_savepoint("implicit")
        .await
        .expect("rollback to savepoint in implicit transaction");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client
        .commit_transaction()
        .await
        .expect("commit implicit transaction");
    client
        .simple_query("SET IMPLICIT_TRANSACTIONS OFF")
        .await
        .expect("implicit transactions off");
    assert_eq!(count(&mut client).await, 4);
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
}

#[tokio::test]
async fn live_rollback_to_transaction_name_is_reported_as_full_rollback() {
    let mut client = savepoint_client().await;
    client
        .execute("BEGIN TRANSACTION outer_tx", &[])
        .await
        .expect("named begin");
    insert(&mut client, 1).await;
    client.save_transaction("inner").await.expect("save");

    assert_usage_error(client.rollback_to_savepoint("outer_tx").await);

    assert!(!client.is_connection_dead());
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
    assert_eq!(count(&mut client).await, 0);
}

#[tokio::test]
async fn live_savepoint_named_like_the_transaction_falls_through_to_it() {
    let mut client = savepoint_client().await;
    client
        .execute("BEGIN TRANSACTION shared", &[])
        .await
        .expect("named begin");
    insert(&mut client, 1).await;
    client.save_transaction("shared").await.expect("save");
    insert(&mut client, 2).await;

    client
        .rollback_to_savepoint("shared")
        .await
        .expect("rollback to the savepoint");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    assert_eq!(count(&mut client).await, 1);

    assert_usage_error(client.rollback_to_savepoint("shared").await);
    assert!(!client.is_connection_dead());
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 0);
    assert_eq!(count(&mut client).await, 0);
}

#[tokio::test]
async fn live_rolling_back_to_a_savepoint_recovers_from_a_failed_statement() {
    let mut client = savepoint_client().await;
    client.begin_transaction().await.expect("begin");
    insert(&mut client, 1).await;
    client.save_transaction("before_batch").await.expect("save");
    insert(&mut client, 2).await;

    let failed = client
        .execute("INSERT #savepoints VALUES (NULL)", &[])
        .await
        .map(drop);
    assert_sql_error(failed, 515);
    client
        .rollback_to_savepoint("before_batch")
        .await
        .expect("rollback after the failed statement");
    insert(&mut client, 4).await;
    client.commit_transaction().await.expect("commit");

    assert_eq!(count(&mut client).await, 2);
    assert_eq!(
        scalar(&mut client, "SELECT SUM(n) FROM #savepoints").await,
        5
    );
}

#[tokio::test]
async fn live_rollback_reaches_a_savepoint_saved_in_sql() {
    let mut client = savepoint_client().await;
    client.begin_transaction().await.expect("begin");
    insert(&mut client, 1).await;
    client
        .simple_query("SAVE TRANSACTION sp")
        .await
        .expect("T-SQL save");
    insert(&mut client, 2).await;

    client
        .rollback_to_savepoint("sp")
        .await
        .expect("rollback to a T-SQL savepoint");
    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client.commit_transaction().await.expect("commit");
    assert_eq!(count(&mut client).await, 1);
}

#[tokio::test]
async fn live_transaction_name_matches_only_in_its_exact_case() {
    let mut client = savepoint_client().await;
    client
        .execute("BEGIN TRANSACTION Outer_Tx", &[])
        .await
        .expect("named begin");
    insert(&mut client, 1).await;

    assert_sql_error(client.rollback_to_savepoint("outer_tx").await, 6401);

    assert_eq!(scalar(&mut client, "SELECT @@TRANCOUNT").await, 1);
    client.commit_transaction().await.expect("commit");
    assert_eq!(count(&mut client).await, 1);
}

#[tokio::test]
async fn live_savepoint_names_follow_a_case_sensitive_database_collation() {
    let mut cfg = common::live_config_or_exit();
    let mut admin = Client::connect(&cfg).await.expect("admin connection");
    let database = format!("mssql_rs_cs_{}", uuid::Uuid::new_v4().simple());
    admin
        .simple_query(format!(
            "CREATE DATABASE [{database}] COLLATE Latin1_General_CS_AS"
        ))
        .await
        .expect("create case-sensitive test database");

    let outcome = async {
        cfg.database(&database);
        let mut client = Client::connect(&cfg).await?;
        client.begin_transaction().await?;
        client.save_transaction("sp").await?;
        let mismatched = client.rollback_to_savepoint("SP").await;
        let trancount = match client
            .simple_query("SELECT @@TRANCOUNT")
            .await?
            .into_first_result()
            .first()
        {
            Some(row) => row.try_get::<i32, _>(0usize)?,
            None => None,
        };
        let exact = client.rollback_to_savepoint("sp").await;
        client.rollback_transaction().await?;
        Ok::<_, Error>((mismatched, trancount, exact))
    }
    .await;

    admin
        .simple_query(format!(
            "ALTER DATABASE [{database}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{database}]"
        ))
        .await
        .expect("drop case-sensitive test database");
    let (mismatched, trancount, exact) = outcome.expect("case-sensitive savepoint session");
    assert_sql_error(mismatched, 6401);
    assert_eq!(trancount, Some(1));
    exact.expect("exact-case rollback to savepoint");
}
