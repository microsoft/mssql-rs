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

/// Relays TDS between the client and `server`. Once the second connection's
/// (the recovery's) login acknowledgement has been written to the client socket
/// in full, the relay writes one byte to the returned probe socket.
///
/// The probe byte is sent after the acknowledgement, so when this runtime's I/O
/// driver reports the probe readable it has also recorded the client socket as
/// readable: the client's next poll reads the acknowledgement without waiting.
async fn relay_reporting_recovery_login_ack(
    server: std::net::SocketAddr,
) -> (std::net::SocketAddr, tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let probe_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let probe = tokio::net::TcpStream::connect(probe_listener.local_addr().unwrap())
        .await
        .unwrap();
    let (probe_writer, _) = probe_listener.accept().await.unwrap();
    probe_writer.set_nodelay(true).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut probe_writer = Some(probe_writer);
        for connection in 0.. {
            let Ok((client, _)) = listener.accept().await else {
                return;
            };
            let upstream = tokio::net::TcpStream::connect(server).await.unwrap();
            // Nagle's algorithm could hold back part of a message after its write returns.
            client.set_nodelay(true).unwrap();
            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = upstream.into_split();
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
                let _ = server_write.shutdown().await;
            });
            let mut probe_writer = if connection == 1 {
                probe_writer.take()
            } else {
                None
            };
            tokio::spawn(async move {
                let mut messages = 0;
                loop {
                    let mut header = [0; 8];
                    if server_read.read_exact(&mut header).await.is_err() {
                        break;
                    }
                    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
                    let mut packet = header.to_vec();
                    packet.resize(length.max(header.len()), 0);
                    if server_read
                        .read_exact(&mut packet[header.len()..])
                        .await
                        .is_err()
                        || client_write.write_all(&packet).await.is_err()
                    {
                        break;
                    }
                    // End of message: the pre-login response, then the login response.
                    if header[1] & 0x01 != 0 {
                        messages += 1;
                        if messages == 2
                            && let Some(mut probe_writer) = probe_writer.take()
                        {
                            probe_writer.write_all(&[1]).await.unwrap();
                        }
                    }
                }
                let _ = client_write.shutdown().await;
            });
        }
    });
    (addr, probe)
}

#[tokio::test]
async fn recovery_finishing_after_cancellation_sends_no_request() {
    use std::task::{Context, Waker};

    let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
    let connections = server.connection_store();
    {
        let registry = server.query_registry();
        let mut registry = registry.lock().await;
        registry.set_session_recovery(true);
    }
    let (relay, probe) = relay_reporting_recovery_login_ack(server.local_addr()).await;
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
        let mut cx = Context::from_waker(Waker::noop());
        // Drive recovery until its whole login acknowledgement is readable by the
        // client, then stop polling.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                assert!(request.as_mut().poll(&mut cx).is_pending());
                tokio::select! {
                    biased;
                    ready = probe.readable() => {
                        ready.unwrap();
                        if probe.try_read(&mut [0]).is_ok_and(|read| read == 1) {
                            break;
                        }
                    }
                    () = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
        })
        .await
        .unwrap();
        // Cancel while the acknowledgement waits unread, so the next poll finds
        // recovery complete and cancellation set together.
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
