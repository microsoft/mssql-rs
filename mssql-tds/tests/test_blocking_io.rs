// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! EXPERIMENT (A0): once a TCP connection has switched to blocking I/O after
//! login, a query must run with no Tokio runtime at all. The client logs in on
//! runtime R; R is then shut down, which kills any socket still registered
//! with its reactor, and the query is driven by `futures::executor::block_on`.

use std::sync::mpsc;
use std::time::Duration;

use mssql_mock_tds::MockTdsServer;
use mssql_tds::connection::client_context::ClientContext;
use mssql_tds::connection::tds_client::{
    CursorPoll, ExecuteOptions, ResultSet, StatementResult, SyncExec, TdsClient,
};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::{CancelHandle, EncryptionOptions, EncryptionSetting};
use tokio::sync::oneshot;

const WATCHDOG: Duration = Duration::from_secs(20);

fn generate_test_password() -> String {
    use rand::Rng;
    const CHARSET: &[u8] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*";
    let mut rng = rand::rng();
    (0..24)
        .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
        .collect()
}

/// The certificate the mock server presents; see
/// `tests/test_certificates/README.md` for generating it.
fn test_identity() -> native_tls::Identity {
    #[cfg(windows)]
    let identity =
        mssql_mock_tds::load_identity_from_file("tests/test_certificates/identity.pfx", "");
    #[cfg(not(windows))]
    let identity = mssql_mock_tds::create_test_identity(
        &std::fs::read("tests/test_certificates/valid_cert.pem").unwrap(),
        &std::fs::read("tests/test_certificates/key.pem").unwrap(),
    );
    identity.expect("generate the test certificates with scripts/generate_mock_tds_server_certs")
}

/// Logs in on a runtime and runs `warm_up` on it, shuts the runtime down, then
/// runs `body` on another thread with no runtime. Returns `body`'s result, or
/// the first error.
fn after_the_runtime_is_gone(
    blocking_io: bool,
    tls: bool,
    warm_up: bool,
    body: impl FnOnce(&mut TdsClient) -> Result<usize, String> + Send + 'static,
) -> Result<usize, String> {
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let (address, shutdown, server_task) = server_runtime.block_on(async {
        let server = match tls {
            true => MockTdsServer::new_with_tls("127.0.0.1:0", Some(test_identity())).await,
            false => MockTdsServer::new("127.0.0.1:0").await,
        }
        .unwrap();
        let address = server.local_addr();
        let (shutdown, receiver) = oneshot::channel();
        let task = tokio::spawn(async move { server.run_with_shutdown(receiver).await });
        (address, shutdown, task)
    });

    let mut context = ClientContext::default();
    context.user_name = "sa".to_string();
    context.password = generate_test_password();
    context.database = "master".to_string();
    context.encryption_options = EncryptionOptions {
        mode: match tls {
            true => EncryptionSetting::Required,
            false => EncryptionSetting::PreferOff,
        },
        trust_server_certificate: true,
        host_name_in_cert: None,
        server_certificate: None,
    };
    context.blocking_io = blocking_io;
    let datasource = format!("tcp:{},{}", address.ip(), address.port());

    let login_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let mut client = login_runtime
        .block_on(TdsConnectionProvider {}.create_client(context, &datasource, None))
        .map_err(|error| format!("login: {error}"))?;
    if warm_up {
        login_runtime.block_on(select_one_twice(&mut client))?;
    }
    login_runtime.shutdown_timeout(Duration::from_secs(5));

    let (done, outcome) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(body(&mut client));
    });
    let result = outcome
        .recv_timeout(WATCHDOG)
        .unwrap_or_else(|_| Err("hung: a read waited on a reactor that no longer runs".into()));

    let _ = shutdown.send(());
    let _ = server_runtime.block_on(async { tokio::time::timeout(WATCHDOG, server_task).await });
    result
}

/// Runs `SELECT 1` twice with a cancel handle attached, as mssql-odbc does.
async fn select_one_twice(client: &mut TdsClient) -> Result<usize, String> {
    let mut rows = 0;
    for _ in 0..2 {
        let cancel = CancelHandle::new();
        client
            .execute(
                "SELECT 1".to_string(),
                ExecuteOptions::new().cancel(&cancel),
            )
            .await
            .map_err(|error| format!("execute: {error}"))?;
        while client
            .next_row()
            .await
            .map_err(|error| format!("next_row: {error}"))?
            .is_some()
        {
            rows += 1;
        }
        client
            .close_query()
            .await
            .map_err(|error| format!("close_query: {error}"))?;
    }
    Ok(rows)
}

fn select_one_after_the_runtime_is_gone(blocking_io: bool, tls: bool) -> Result<usize, String> {
    after_the_runtime_is_gone(blocking_io, tls, false, |client| {
        futures::executor::block_on(select_one_twice(client))
    })
}

/// SYNC SPIKE: `SELECT 1` executes, positions, reads its row and closes
/// through the synchronous `try_*` calls alone. No executor is available, so
/// any step that needed one fails. Returns how many executes completed.
fn select_one_with_no_executor(client: &mut TdsClient) -> Result<usize, String> {
    for round in 0..3 {
        let cancel = CancelHandle::new();
        match client.try_execute_blocking("SELECT 1", ExecuteOptions::new().cancel(&cancel)) {
            SyncExec::Done(Ok(StatementResult::Rows)) => {}
            SyncExec::Done(other) => return Err(format!("round {round}: {other:?}")),
            SyncExec::Sent => return Err(format!("round {round}: the response needed the parser")),
            SyncExec::NotStarted(_) => return Err(format!("round {round}: not started")),
        }
        match client.try_next_row_cursor() {
            Ok(CursorPoll::Ready(true)) => {}
            other => return Err(format!("round {round}: next row {other:?}")),
        }
        match client.try_read_row_column(0) {
            Ok(CursorPoll::Ready(_)) => {}
            other => return Err(format!("round {round}: read column {other:?}")),
        }
        // What SQLFetch does after a row: look past it, which reads the DONE.
        match client.try_peek_past_current_row() {
            Ok(CursorPoll::Ready(false)) => {}
            other => return Err(format!("round {round}: peek past the row {other:?}")),
        }
        match client.try_abandon_query() {
            CursorPoll::Ready(()) => {}
            CursorPoll::Pending => return Err(format!("round {round}: close needed the parser")),
        }
        if client.has_open_batch() {
            return Err(format!("round {round}: the batch is still open"));
        }
    }
    Ok(3)
}

#[test]
fn a_blocking_connection_runs_queries_without_any_tokio_runtime() {
    assert_eq!(select_one_after_the_runtime_is_gone(true, false), Ok(2));
}

/// The warm-up fills the COLMETADATA cache the spike matches against.
#[test]
fn the_sync_spike_runs_a_query_without_polling_any_future() {
    for tls in [false, true] {
        assert_eq!(
            after_the_runtime_is_gone(true, tls, true, select_one_with_no_executor),
            Ok(3),
            "tls={tls}"
        );
    }
}

/// Falsifies the test above: without blocking I/O nothing is started.
#[test]
fn the_sync_spike_does_not_start_on_an_asynchronous_connection() {
    let result = after_the_runtime_is_gone(false, false, true, |client| {
        let cancel = CancelHandle::new();
        match client.try_execute_blocking("SELECT 1", ExecuteOptions::new().cancel(&cancel)) {
            SyncExec::NotStarted(_) => Ok(0),
            _ => Err("started".to_string()),
        }
    });
    assert_eq!(result, Ok(0));
}

#[test]
fn a_blocking_tls_connection_runs_queries_without_any_tokio_runtime() {
    assert_eq!(select_one_after_the_runtime_is_gone(true, true), Ok(2));
}

/// Falsifies the tests above: the same steps on the asynchronous transport
/// fail after login, because its socket needs the reactor that is gone.
#[test]
fn an_asynchronous_connection_needs_the_runtime_it_logged_in_on() {
    for tls in [false, true] {
        let error = select_one_after_the_runtime_is_gone(false, tls).unwrap_err();
        assert!(!error.starts_with("login"), "tls={tls}: {error}");
    }
}

/// SYNC SPIKE: with Data Classification negotiated (mssql-odbc requests it at
/// login), a result set the server sent no DATACLASSIFICATION for completes
/// synchronously, and one it classified is left to the async path, which
/// attaches the classification.
#[test]
fn the_sync_spike_leaves_a_classified_result_to_the_async_path() {
    use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
    use mssql_tds::token::data_classification::DataClassificationVersion;

    const PLAIN: &str = "SELECT ID FROM PEOPLE";
    const CLASSIFIED: &str = "SELECT SSN FROM PEOPLE";
    let one_int = || {
        QueryResponse::new(
            vec![ColumnDefinition::new("v", SqlDataType::Int)],
            vec![Row::new(vec![ColumnValue::Int(7)])],
        )
    };
    // DATACLASSIFICATION v2: one label "L"/"1", no information types, rank 0,
    // one column carrying that label.
    let mut token = vec![0xA3, 1, 0, 1, b'L', 0, 1, b'1', 0, 0, 0];
    token.extend_from_slice(&0i32.to_le_bytes());
    token.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0xFF, 0xFF]);
    token.extend_from_slice(&0i32.to_le_bytes());

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (address, shutdown, server_task) = runtime.block_on(async {
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        {
            let registry = server.query_registry();
            let mut registry = registry.lock().await;
            registry.register(PLAIN, one_int());
            registry.register_with_data_classification(CLASSIFIED, one_int(), token);
        }
        let address = server.local_addr();
        let (shutdown, receiver) = oneshot::channel();
        let task = tokio::spawn(async move { server.run_with_shutdown(receiver).await });
        (address, shutdown, task)
    });
    let mut context = ClientContext::default();
    context.user_name = "sa".to_string();
    context.password = generate_test_password();
    context.encryption_options = EncryptionOptions {
        mode: EncryptionSetting::PreferOff,
        trust_server_certificate: true,
        host_name_in_cert: None,
        server_certificate: None,
    };
    context.blocking_io = true;
    context.requested_data_classification_version = Some(DataClassificationVersion::Version2);
    let datasource = format!("tcp:{},{}", address.ip(), address.port());
    let mut client = runtime
        .block_on(TdsConnectionProvider {}.create_client(context, &datasource, None))
        .unwrap();

    for (sql, classified) in [(PLAIN, false), (CLASSIFIED, true), (PLAIN, false)] {
        // Fills the COLMETADATA cache with this statement's metadata.
        runtime
            .block_on(client.execute(sql.to_string(), ()))
            .unwrap();
        runtime.block_on(client.close_query()).unwrap();

        let attempt = client.try_execute_blocking(sql, ExecuteOptions::new());
        let result = match (attempt, classified) {
            (SyncExec::Done(result), false) => result.unwrap(),
            (SyncExec::Sent, true) => runtime.block_on(client.position_after_sync_send()).unwrap(),
            (SyncExec::Done(_), true) => {
                panic!("{sql}: the classified result completed synchronously")
            }
            (SyncExec::Sent, false) => panic!("{sql}: the plain result needed the parser"),
            (SyncExec::NotStarted(_), _) => panic!("{sql}: not started"),
        };
        assert_eq!(result, StatementResult::Rows, "{sql}");
        assert_eq!(client.data_classification().is_some(), classified, "{sql}");
        runtime.block_on(client.close_query()).unwrap();
    }

    let _ = shutdown.send(());
    let _ = runtime.block_on(async { tokio::time::timeout(WATCHDOG, server_task).await });
}
