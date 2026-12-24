// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mssql_mock_tds::{MockTdsServer, QueryResponse};
use mssql_tds::connection::client_context::{
    ClientContext, EntraIdTokenFactory, TdsAuthenticationMethod,
};
use mssql_tds::connection::tds_client::{ExecuteOptions, ResultSet};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::{CancelHandle, EncryptionSetting, TdsResult};
use mssql_tds::error::Error;
use tokio::sync::{Notify, oneshot};

#[derive(Clone, Copy, Debug)]
enum RecoveryFailure {
    ProviderCancellation,
    FactoryCancellation,
    CommandCancellation,
    FinalAttemptCommandCancellation,
    ConnectionError,
}

#[derive(Clone)]
struct RecoveryCredential {
    calls: Arc<AtomicUsize>,
    failure: RecoveryFailure,
    failure_call: usize,
    recovery_started: Arc<Notify>,
}

#[async_trait]
impl EntraIdTokenFactory for RecoveryCredential {
    async fn create_token(
        &self,
        _spn: String,
        _sts_url: String,
        _auth_method: TdsAuthenticationMethod,
    ) -> TdsResult<Vec<u8>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call > 0 && call < self.failure_call {
            return Err(Error::ConnectionError("retryable recovery failure".into()));
        }
        if call == self.failure_call {
            return Err(match self.failure {
                RecoveryFailure::ProviderCancellation => Error::TokenAcquisitionCancelled,
                RecoveryFailure::FactoryCancellation => {
                    Error::OperationCancelledError("credential cancelled".into())
                }
                RecoveryFailure::CommandCancellation
                | RecoveryFailure::FinalAttemptCommandCancellation => {
                    self.recovery_started.notify_one();
                    return std::future::pending().await;
                }
                RecoveryFailure::ConnectionError => {
                    Error::ConnectionError("retryable recovery failure".into())
                }
            });
        }
        Ok("recovery-token"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect())
    }
}

#[tokio::test]
async fn recovery_stops_on_cancellation_but_retries_connection_errors() {
    for failure in [
        RecoveryFailure::ProviderCancellation,
        RecoveryFailure::FactoryCancellation,
        RecoveryFailure::CommandCancellation,
        RecoveryFailure::FinalAttemptCommandCancellation,
        RecoveryFailure::ConnectionError,
    ] {
        for retry_count in [1, 3] {
            let failure_call =
                if matches!(failure, RecoveryFailure::FinalAttemptCommandCancellation) {
                    retry_count as usize
                } else {
                    1
                };
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let addr = server.local_addr();
            let registry = server.query_registry();
            let connections = server.connection_store();
            let closing_query = "SELECT 1 AS close_session";
            {
                let mut registry = registry.lock().await;
                registry.set_session_recovery(true);
                registry.register(closing_query, QueryResponse::select_one());
                registry.close_connection_after(closing_query);
            }
            let (shutdown, shutdown_rx) = oneshot::channel();
            let handle = tokio::spawn(server.run_with_shutdown(shutdown_rx));

            let calls = Arc::new(AtomicUsize::new(0));
            let recovery_started = Arc::new(Notify::new());
            let mut context = ClientContext::default();
            context.database = "master".into();
            context.connect_retry_count = retry_count;
            context.connect_retry_interval = 0;
            context.encryption_options.mode = EncryptionSetting::PreferOff;
            context.tds_authentication_method =
                TdsAuthenticationMethod::ActiveDirectoryTokenCredential;
            context.auth_method_map.insert(
                TdsAuthenticationMethod::ActiveDirectoryTokenCredential,
                Box::new(RecoveryCredential {
                    calls: calls.clone(),
                    failure,
                    failure_call,
                    recovery_started: recovery_started.clone(),
                }),
            );
            let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
            let mut client = TdsConnectionProvider {}
                .create_client(context, &datasource, None)
                .await
                .unwrap();
            assert!(client.is_session_recovery_enabled());
            client.execute(closing_query.into(), ()).await.unwrap();
            while client.next_row().await.unwrap().is_some() {}
            client.close_query().await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let store = connections.lock().await;
                    if store.all().keys().any(|id| store.is_transport_closed(*id)) {
                        break;
                    }
                    drop(store);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            // Exercise recovery cancellation independently of when the OS exposes the peer's FIN.
            client.mark_connection_dead();

            let cancel = CancelHandle::new();
            let requests_admitted = client.requests_admitted();
            let execute = client.execute(
                "SELECT 2".into(),
                ExecuteOptions {
                    cancel: Some(&cancel),
                    ..Default::default()
                },
            );
            let result = if matches!(
                failure,
                RecoveryFailure::CommandCancellation
                    | RecoveryFailure::FinalAttemptCommandCancellation
            ) {
                let (result, ()) = tokio::join!(execute, async {
                    tokio::time::timeout(Duration::from_secs(15), recovery_started.notified())
                        .await
                        .expect("recovery did not reach the token factory");
                    cancel.cancel();
                });
                result
            } else {
                execute.await
            };
            let retried = matches!(failure, RecoveryFailure::ConnectionError) && retry_count > 1;
            if retried {
                result.unwrap();
                client.close_query().await.unwrap();
            } else {
                let error = result.unwrap_err();
                if matches!(failure, RecoveryFailure::ConnectionError) {
                    assert!(
                        matches!(error, Error::SessionRecoveryFailed { attempts: 1, .. }),
                        "{failure:?}, retry_count={retry_count}: {error:?}"
                    );
                } else if matches!(failure, RecoveryFailure::ProviderCancellation) {
                    assert!(
                        matches!(error, Error::TokenAcquisitionCancelled),
                        "{failure:?}, retry_count={retry_count}: {error:?}"
                    );
                } else {
                    assert!(
                        matches!(error, Error::OperationCancelledError(_)),
                        "{failure:?}, retry_count={retry_count}: {error:?}"
                    );
                }
            }

            let recovery_attempts = failure_call + usize::from(retried);
            assert_eq!(calls.load(Ordering::SeqCst), recovery_attempts + 1);
            assert_eq!(client.connection_recovery_count(), u32::from(retried));
            assert_eq!(
                client.requests_admitted(),
                requests_admitted + u64::from(retried)
            );
            client.close_connection().await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let store = connections.lock().await;
                    let requests: usize = store
                        .all()
                        .values()
                        .map(|info| info.transaction_descriptor_headers.len())
                        .sum();
                    if store.count() == recovery_attempts + 1
                        && requests == (if retried { 2 } else { 1 })
                    {
                        break;
                    }
                    drop(store);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            {
                let store = connections.lock().await;
                let recovery: Vec<_> = store
                    .all()
                    .iter()
                    .filter(|(id, _)| {
                        store
                            .login_details(**id)
                            .is_some_and(|info| info.recovery_login)
                    })
                    .collect();
                assert_eq!(recovery.len(), recovery_attempts);
                assert!(recovery[0].1.transaction_descriptor_headers.is_empty());
                assert!(!recovery[0].1.authenticated);
            }
            shutdown.send(()).unwrap();
            handle.await.unwrap().unwrap();
        }
    }
}

#[tokio::test]
async fn request_snapshots_do_not_signal_transport_closure() {
    for with_shutdown in [false, true] {
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let connections = server.connection_store();
        let closing_query = "SELECT 1 AS close_session";
        {
            let registry = server.query_registry();
            let mut registry = registry.lock().await;
            registry.register(closing_query, QueryResponse::select_one());
            registry.close_connection_after(closing_query);
        }
        let (shutdown, shutdown_rx) = oneshot::channel();
        let handle = tokio::spawn(async move {
            if with_shutdown {
                server.run_with_shutdown(shutdown_rx).await
            } else {
                server.run().await
            }
        });
        let mut context = ClientContext::default();
        context.user_name = "mock-user".into();
        context.password = "mock-password".into();
        context.encryption_options.mode = EncryptionSetting::PreferOff;
        let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
        let mut client = TdsConnectionProvider {}
            .create_client(context, &datasource, None)
            .await
            .unwrap();
        client.execute("SELECT 1".into(), ()).await.unwrap();
        while client.next_row().await.unwrap().is_some() {}
        client.close_query().await.unwrap();
        let id = {
            let store = connections.lock().await;
            let (&id, info) = store.all().first_key_value().unwrap();
            assert_eq!(info.transaction_descriptor_headers.len(), 1);
            assert!(!store.is_transport_closed(id));
            id
        };
        client.execute(closing_query.into(), ()).await.unwrap();
        while client.next_row().await.unwrap().is_some() {}
        client.close_query().await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !connections.lock().await.is_transport_closed(id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        client.close_connection().await.unwrap();
        {
            let mut store = connections.lock().await;
            store.clear();
            assert_eq!(store.count(), 0);
            assert!(!store.is_transport_closed(id));
        }
        if with_shutdown {
            shutdown.send(()).unwrap();
            handle.await.unwrap().unwrap();
        } else {
            handle.abort();
            assert!(handle.await.unwrap_err().is_cancelled());
        }
    }
}

#[tokio::test]
async fn recovery_finishing_after_cancellation_sends_no_request() {
    use mssql_tds::test_client_support::{WakeRecorder, relay_holding_login_ack};
    use std::task::Context;

    let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
    let connections = server.connection_store();
    {
        let registry = server.query_registry();
        let mut registry = registry.lock().await;
        registry.set_session_recovery(true);
    }
    // Connection one is the recovery's.
    let (relay, mut held, release) = relay_holding_login_ack(server.local_addr(), 1).await;
    let (shutdown, shutdown_rx) = oneshot::channel();
    let handle = tokio::spawn(server.run_with_shutdown(shutdown_rx));
    let mut context = ClientContext::default();
    context.user_name = "mock-user".into();
    context.password = "mock-password".into();
    context.connect_retry_count = 1;
    context.encryption_options.mode = EncryptionSetting::PreferOff;
    let datasource = format!("tcp:{},{}", relay.ip(), relay.port());
    let mut client = TdsConnectionProvider {}
        .create_client(context, &datasource, None)
        .await
        .unwrap();
    client.mark_connection_dead();
    let admitted = client.requests_admitted();
    let cancel = CancelHandle::new();
    {
        let mut request =
            Box::pin(client.execute("SELECT 1".into(), ExecuteOptions::new().cancel(&cancel)));
        let wakes = Arc::new(WakeRecorder::default());
        let waker = wakes.waker();
        let mut cx = Context::from_waker(&waker);
        // Drive recovery until the server has acknowledged its login.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                assert!(request.as_mut().poll(&mut cx).is_pending());
                tokio::select! {
                    biased;
                    held = &mut held => break held.unwrap(),
                    () = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
        })
        .await
        .unwrap();
        // Recovery now waits only on its own transport's read of that acknowledgement.
        assert!(request.as_mut().poll(&mut cx).is_pending());
        wakes.reset();
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), wakes.woken())
            .await
            .expect("the client transport never reported the acknowledgement readable");
        // Cancel before the next poll, which then finds recovery complete and
        // cancellation set together.
        cancel.cancel();
        assert!(matches!(
            request.await,
            Err(Error::OperationCancelledError(_))
        ));
    }
    assert_eq!(client.requests_admitted(), admitted);
    assert_eq!(client.connection_recovery_count(), 1);
    assert!(!client.is_connection_dead());
    {
        let store = connections.lock().await;
        let (_, recovered) = store
            .all()
            .iter()
            .find(|(id, _)| {
                store
                    .login_details(**id)
                    .is_some_and(|login| login.recovery_login)
            })
            .unwrap();
        assert!(
            recovered.transaction_descriptor_headers.is_empty(),
            "the cancelled request reached the server"
        );
    }
    // The recovered session still serves the next request.
    client.execute("SELECT 1".into(), ()).await.unwrap();
    while client.next_row().await.unwrap().is_some() {}
    client.close_query().await.unwrap();
    client.close_connection().await.unwrap();
    shutdown.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

/// Sleeps when `message` is logged, standing in for work that outlasts a
/// deadline inside the poll that logs it.
struct SleepOnEvent {
    message: &'static str,
    sleep: Duration,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SleepOnEvent {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Message<'a>(&'a str, bool);
        impl tracing::field::Visit for Message<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" && format!("{value:?}") == self.0 {
                    self.1 = true;
                }
            }
        }
        let mut message = Message(self.message, false);
        event.record(&mut message);
        if message.1 {
            std::thread::sleep(self.sleep);
        }
    }
}

#[tokio::test]
async fn deadline_crossed_while_adopting_recovery_admits_and_writes_nothing() {
    use mssql_tds::connection::tds_client::PreparedStatement;
    use mssql_tds::datatypes::sqltypes::SqlType;
    use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};
    use mssql_tds::message::transaction_management::TransactionIsolationLevel;
    use tracing_subscriber::layer::SubscriberExt;

    // The recovery's login completes, then adopting it crosses the deadline in
    // the same poll, before the request is admitted.
    let _crossing =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(SleepOnEvent {
            message: "Reconnection successful",
            sleep: Duration::from_millis(400),
        }));
    for request in ["batch", "sp_executesql", "prepared", "begin_transaction"] {
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let connections = server.connection_store();
        server
            .query_registry()
            .lock()
            .await
            .set_session_recovery(true);
        let (shutdown, shutdown_rx) = oneshot::channel();
        let handle = tokio::spawn(server.run_with_shutdown(shutdown_rx));
        let mut context = ClientContext::default();
        context.user_name = "mock-user".into();
        context.password = "mock-password".into();
        context.connect_retry_count = 1;
        context.encryption_options.mode = EncryptionSetting::PreferOff;
        let mut client = TdsConnectionProvider {}
            .create_client(context, &format!("tcp:{},{}", addr.ip(), addr.port()), None)
            .await
            .unwrap();
        client.mark_connection_dead();
        let admitted = client.requests_admitted();
        let options = ExecuteOptions::new()
            .timeout_secs(30)
            .deadline(std::time::Instant::now() + Duration::from_millis(300));
        let error = match request {
            "batch" => client.execute("SELECT 1".into(), options).await.map(drop),
            "sp_executesql" => client
                .execute_sp_executesql(
                    "SELECT @p".into(),
                    vec![RpcParameter::new(
                        Some("@p".into()),
                        StatusFlags::NONE,
                        SqlType::Int(Some(1)),
                    )],
                    options,
                )
                .await
                .map(drop),
            "prepared" => client
                .execute_prepared(
                    &mut PreparedStatement::new("SELECT 1"),
                    Vec::new(),
                    &mut None,
                    options,
                )
                .await
                .map(drop),
            _ => {
                client
                    .begin_transaction_with_options(
                        TransactionIsolationLevel::NoChange,
                        None,
                        options,
                    )
                    .await
            }
        }
        .unwrap_err();
        assert!(
            matches!(error, Error::TimeoutError(_)),
            "{request}: {error:?}"
        );
        assert_eq!(client.requests_admitted(), admitted, "{request}");
        assert_eq!(client.connection_recovery_count(), 1, "{request}");
        assert!(!client.is_connection_dead(), "{request}");
        {
            let store = connections.lock().await;
            let (_, recovered) = store
                .all()
                .iter()
                .find(|(id, _)| {
                    store
                        .login_details(**id)
                        .is_some_and(|login| login.recovery_login)
                })
                .unwrap();
            assert!(
                recovered.transaction_descriptor_headers.is_empty()
                    && recovered.transaction_manager_requests.is_empty(),
                "{request}: the request reached the server after its deadline"
            );
        }
        // The recovered session still serves the next request.
        client.execute("SELECT 1".into(), ()).await.unwrap();
        while client.next_row().await.unwrap().is_some() {}
        client.close_query().await.unwrap();
        client.close_connection().await.unwrap();
        shutdown.send(()).unwrap();
        handle.await.unwrap().unwrap();
    }
}
