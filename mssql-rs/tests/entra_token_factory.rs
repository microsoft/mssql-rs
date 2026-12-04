// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use mssql_mock_tds::MockTdsServer;
use mssql_rs::{
    AuthMethod, Client, Config, EncryptionLevel, EntraAuthenticationMethod, EntraIdTokenFactory,
    EntraTokenChallenge, EntraTokenError, Error,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;

const CHALLENGED_SPN: &str = "https://database.windows.net/";
const FAKE_TOKEN: &str = "mock-fedauth-token";
const REJECTED_SPN: &str = "unexpected FedAuth SPN";

struct TestFactory {
    expected_spn: &'static str,
    expected_auth_method: EntraAuthenticationMethod,
    call_count: Arc<AtomicUsize>,
    failure: Option<Failure>,
}

#[derive(Clone, Copy)]
enum Failure {
    Cancelled,
    Transient,
}

#[async_trait::async_trait]
impl EntraIdTokenFactory for TestFactory {
    async fn create_token(
        &self,
        challenge: EntraTokenChallenge,
    ) -> Result<String, EntraTokenError> {
        self.call_count.fetch_add(1, Ordering::Relaxed);
        assert_eq!(challenge.spn, CHALLENGED_SPN);
        assert_eq!(
            challenge.sts_url,
            "https://login.microsoftonline.com/test-tenant/"
        );
        assert_eq!(challenge.auth_method, self.expected_auth_method);
        if challenge.spn != self.expected_spn {
            return Err(EntraTokenError::Rejected(REJECTED_SPN.to_string()));
        }
        match self.failure {
            Some(Failure::Cancelled) => Err(EntraTokenError::Cancelled),
            Some(Failure::Transient) => Err(EntraTokenError::Transient(
                "temporary identity outage".into(),
            )),
            None => Ok(FAKE_TOKEN.to_string()),
        }
    }
}

async fn connect_with_factory(
    expected_spn: &'static str,
    auth_method: EntraAuthenticationMethod,
    failure: Option<Failure>,
    retry_count: u32,
    expected_connections: usize,
) -> (usize, Option<Error>) {
    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = server.local_addr();
    let connections = server.connection_store();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

    let call_count = Arc::new(AtomicUsize::new(0));
    let mut cfg = Config::new();
    cfg.host(addr.ip().to_string())
        .port(addr.port())
        .encryption(EncryptionLevel::Off)
        .connect_retry_count(retry_count)
        .connect_retry_interval(0)
        .login_timeout(Some(5))
        .authentication(AuthMethod::entra_token_factory_for(
            auth_method,
            TestFactory {
                expected_spn,
                expected_auth_method: auth_method,
                call_count: Arc::clone(&call_count),
                failure,
            },
        ));
    let cfg = cfg.clone();
    assert!(cfg.to_client_context().access_token.is_none());
    assert_eq!(call_count.load(Ordering::Relaxed), 0);

    let should_accept = expected_spn == CHALLENGED_SPN && failure.is_none();
    let result = Client::connect(&cfg).await.map(drop);
    let error = if should_accept {
        result.expect("accepted challenge completes login");
        None
    } else {
        let err = result.expect_err("rejected challenge must not complete login");
        assert!(
            matches!(
                &err,
                Error::Tds(mssql_tds::error::Error::UsageError(message))
                    if message == REJECTED_SPN
            ) || matches!(
                &err,
                Error::Tds(mssql_tds::error::Error::ConnectionError(message))
                    if message == "temporary identity outage"
            ) || matches!(
                &err,
                Error::Tds(mssql_tds::error::Error::TokenAcquisitionCancelled)
            ),
            "unexpected login error: {err}"
        );
        Some(err)
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        while connections.lock().await.count() < expected_connections
            || !connections
                .lock()
                .await
                .is_transport_closed(expected_connections as u64 - 1)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("mock server observed transport closure");
    {
        let store = connections.lock().await;
        assert_eq!(store.count(), expected_connections);
        for index in 0..expected_connections as u64 {
            let connection = store.get(index).expect("mock server captured Login7");
            assert!(connection.fedauth_workflow.is_some());
            assert_eq!(connection.authenticated, should_accept);
            if should_accept {
                assert_eq!(
                    connection.received_token_as_string().as_deref(),
                    Some(FAKE_TOKEN)
                );
            } else {
                assert!(connection.received_token.is_none());
            }
        }
    }
    shutdown_tx.send(()).expect("stop mock server");
    server_task
        .await
        .expect("join mock server")
        .expect("mock server ran");

    (call_count.load(Ordering::Relaxed), error)
}

#[tokio::test]
async fn factory_can_supply_token_for_expected_spn() {
    let (calls, error) = connect_with_factory(
        CHALLENGED_SPN,
        EntraAuthenticationMethod::TokenCredential,
        None,
        0,
        1,
    )
    .await;
    assert_eq!(calls, 1);
    assert!(error.is_none());
}

#[tokio::test]
async fn factory_can_reject_spn_without_sending_token() {
    let (calls, error) = connect_with_factory(
        "https://different-audience.invalid/",
        EntraAuthenticationMethod::TokenCredential,
        None,
        0,
        1,
    )
    .await;
    assert_eq!(calls, 1);
    assert!(error.is_some());
}

#[tokio::test]
async fn transient_token_error_retries_the_login() {
    let (calls, error) = connect_with_factory(
        CHALLENGED_SPN,
        EntraAuthenticationMethod::TokenCredential,
        Some(Failure::Transient),
        1,
        2,
    )
    .await;
    assert_eq!(calls, 2);
    assert!(
        error
            .expect("transient failure should fail after retries")
            .to_string()
            .contains("temporary identity outage")
    );
}

#[tokio::test]
async fn factory_receives_the_configured_auth_method() {
    let (calls, error) = connect_with_factory(
        CHALLENGED_SPN,
        EntraAuthenticationMethod::ManagedIdentity,
        None,
        0,
        1,
    )
    .await;
    assert_eq!(calls, 1);
    assert!(error.is_none());
}

#[tokio::test]
async fn cancelled_token_acquisition_does_not_retry() {
    let (calls, error) = connect_with_factory(
        CHALLENGED_SPN,
        EntraAuthenticationMethod::TokenCredential,
        Some(Failure::Cancelled),
        1,
        1,
    )
    .await;
    assert_eq!(calls, 1);
    assert!(matches!(
        error,
        Some(Error::Tds(
            mssql_tds::error::Error::TokenAcquisitionCancelled
        ))
    ));
}
