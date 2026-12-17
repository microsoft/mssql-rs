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
use mssql_tds::connection::tds_client::{ExecuteOptions, ResultSet};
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

/// Logs in on a runtime that is then shut down, and runs `SELECT 1` twice
/// (cancel handle attached, as mssql-odbc does) without any runtime. Returns
/// the rows read, or the first error.
fn select_one_after_the_runtime_is_gone(blocking_io: bool, tls: bool) -> Result<usize, String> {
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
    login_runtime.shutdown_timeout(Duration::from_secs(5));

    let (done, outcome) = mpsc::channel();
    std::thread::spawn(move || {
        let result = futures::executor::block_on(async {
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
        });
        let _ = done.send(result);
    });
    let result = outcome
        .recv_timeout(WATCHDOG)
        .unwrap_or_else(|_| Err("hung: a read waited on a reactor that no longer runs".into()));

    let _ = shutdown.send(());
    let _ = server_runtime.block_on(async { tokio::time::timeout(WATCHDOG, server_task).await });
    result
}

#[test]
fn a_blocking_connection_runs_queries_without_any_tokio_runtime() {
    assert_eq!(select_one_after_the_runtime_is_gone(true, false), Ok(2));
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
