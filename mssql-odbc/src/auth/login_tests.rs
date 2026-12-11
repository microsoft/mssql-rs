// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! A LOGIN7 against the mock server for the OS-identity authentication methods,
//! driven through the driver's transform and configure steps. Only the token
//! acquisition is replaced, with a custom factory registered in the slot the
//! driver filled, so these also cover the caller-supplied callback path.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mssql_mock_tds::MockTdsServer;
use mssql_tds::connection::client_context::{
    ClientContext, EntraIdTokenFactory, TdsAuthenticationMethod,
};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::{EncryptionOptions, EncryptionSetting, TdsResult};

use super::entra::configure_auth;
use crate::connection::odbc_authentication_transformer::transform_auth;

type Calls = Arc<Mutex<Vec<(String, String, TdsAuthenticationMethod)>>>;

/// Stands in for the OS-identity acquisition, which needs a real tenant.
#[derive(Clone)]
struct RecordingFactory {
    calls: Calls,
}

#[async_trait]
impl EntraIdTokenFactory for RecordingFactory {
    async fn create_token(
        &self,
        spn: String,
        sts_url: String,
        auth_method: TdsAuthenticationMethod,
    ) -> TdsResult<Vec<u8>> {
        self.calls
            .lock()
            .expect("call capture mutex poisoned")
            .push((spn, sts_url, auth_method));
        Ok(MOCK_TOKEN
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect())
    }
}

const MOCK_TOKEN: &str = "integrated.mock.token";
const MSAL_WORKFLOW_INTEGRATED: u8 = 0x02;

/// Drives `keyword` from the connection string through the driver's
/// transform and configure steps and a real LOGIN7 against the mock
/// server, with only the token acquisition replaced.
fn connect_with(keyword: &str) {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let server = MockTdsServer::new("127.0.0.1:0")
            .await
            .expect("mock server");
        let addr = server.local_addr();
        let store = server.connection_store();
        let (shutdown, rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let _ = server.run_with_shutdown(rx).await;
        });

        // UID/PWD must not reach LOGIN7: the OS identity is the credential.
        let resolved = transform_auth(Some(keyword), None, "user@contoso.com", "pw", None);
        let mut context = ClientContext::default();
        configure_auth(&mut context, resolved, "mock").expect("supported");
        assert!(context.user_name.is_empty() && context.password.is_empty());

        let calls = Calls::default();
        let slot = context
            .auth_method_map
            .get_mut(&TdsAuthenticationMethod::ActiveDirectoryIntegrated)
            .expect("the factory must be keyed where mssql-tds looks it up");
        *slot = Box::new(RecordingFactory {
            calls: Arc::clone(&calls),
        });
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
        let client = TdsConnectionProvider {}
            .create_client(context, &datasource, None)
            .await
            .expect("login");

        {
            let calls = calls.lock().expect("call capture mutex poisoned");
            assert_eq!(calls.len(), 1, "one token per connection, no caching");
            assert_eq!(
                calls[0].2,
                TdsAuthenticationMethod::ActiveDirectoryIntegrated
            );
            assert!(calls[0].1.starts_with("https://"), "STS from FEDAUTHINFO");
        }
        {
            let store = store.lock().await;
            let info = store.all().values().last().expect("recorded connection");
            assert_eq!(info.fedauth_workflow, Some(MSAL_WORKFLOW_INTEGRATED));
            assert_eq!(info.received_token_as_string().as_deref(), Some(MOCK_TOKEN));
        }

        drop(client);
        let _ = shutdown.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    });
}

#[test]
fn integrated_logs_in_with_the_integrated_workflow() {
    connect_with("ActiveDirectoryIntegrated");
}

#[cfg(not(windows))]
#[test]
fn interactive_off_windows_logs_in_as_integrated() {
    connect_with("ActiveDirectoryInteractive");
}
