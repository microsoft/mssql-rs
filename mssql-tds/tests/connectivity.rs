// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(test)]
mod common;

mod connectivity {

    use std::{collections::HashMap, env, sync::Arc};

    use azure_core::cloud::{CloudConfiguration, CustomConfiguration};
    use azure_core::credentials::TokenCredential;
    use azure_core::http::ClientOptions;
    use mssql_tds::connection::client_context::CloneableEntraIdTokenFactory;

    use crate::common::{build_tcp_datasource, create_context, get_scalar_value, init_tracing};
    use azure_identity::{
        DeveloperToolsCredential, ManagedIdentityCredential, ManagedIdentityCredentialOptions,
    };
    use dotenv::dotenv;
    use mssql_tds::connection::tds_client::ResultSet;
    use mssql_tds::core::EncryptionOptions;
    use mssql_tds::datatypes::column_values::ColumnValues;
    use mssql_tds::{
        connection::client_context::{ClientContext, EntraIdTokenFactory, TdsAuthenticationMethod},
        connection_provider::tds_connection_provider::TdsConnectionProvider,
        core::{EncryptionSetting, TdsResult},
        message::login_options::ApplicationIntent,
    };

    // The scope we want an access token for.
    // For Azure SQL Database, the usual resource is "https://database.windows.net/.default".
    const SCOPE: &str = "https://database.windows.net/.default";

    async fn generate_access_token() -> String {
        let credential = DeveloperToolsCredential::new(None);

        let token_response = credential.unwrap().get_token(&[SCOPE], None).await;

        let secret = token_response.as_ref().unwrap().token.secret();
        debug_assert!(!secret.is_empty(), "empty access token");
        secret.to_string()
    }

    /// Acquires a token for the methods these tests connect with. Any other
    /// method, and a credential that cannot produce a token, is reported as an
    /// error through the token factory, so the test fails its connection with
    /// the reason instead of panicking here.
    async fn generate_access_token_with_sts_and_resource(
        spn: String,
        sts: String,
        auth_method: &TdsAuthenticationMethod,
    ) -> TdsResult<String> {
        fn token_error(error: azure_core::Error) -> mssql_tds::error::Error {
            mssql_tds::error::Error::Security(
                mssql_tds::security::SecurityError::AuthenticationDenied(format!(
                    "the test could not acquire an access token: {error}"
                )),
            )
        }
        let scopes = &[spn.as_ref()];
        // `CustomConfiguration` is `#[non_exhaustive]`, so it must be built by
        // mutating a default; the field-reassign lint does not fire on it.
        let mut custom = CustomConfiguration::default();
        custom.authority_host = sts;
        let client_options = ClientOptions {
            cloud: Some(Arc::new(CloudConfiguration::Custom(custom))),
            ..Default::default()
        };
        let token_response = match auth_method {
            TdsAuthenticationMethod::ActiveDirectoryManagedIdentity => {
                let options = ManagedIdentityCredentialOptions {
                    client_options,
                    user_assigned_id: None,
                };
                ManagedIdentityCredential::new(Some(options))
                    .map_err(token_error)?
                    .get_token(scopes, None)
                    .await
            }
            TdsAuthenticationMethod::ActiveDirectoryDefault => {
                DeveloperToolsCredential::new(None)
                    .map_err(token_error)?
                    .get_token(scopes, None)
                    .await
            }
            other => {
                return Err(mssql_tds::error::Error::UsageError(format!(
                    "the connectivity tests acquire no token for {other:?}"
                )));
            }
        }
        .map_err(token_error)?;

        let secret = token_response.token.secret();
        debug_assert!(!secret.is_empty(), "empty access token");
        Ok(secret.to_string())
    }

    pub fn create_context_with_accesstoken(access_token: String) -> ClientContext {
        dotenv().ok();
        println!(
            "This test expects that `az login --tenant E8F4741A-817A-403A-B28F-200D2B07D656` was run to get a token."
        );
        init_tracing();

        let mut context = ClientContext::default();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::On,
            trust_server_certificate: false,
            host_name_in_cert: env::var("CERT_HOST_NAME").ok(),
            server_certificate: None,
        };
        context.tds_authentication_method = TdsAuthenticationMethod::AccessToken;
        context.access_token = Some(access_token);
        context
    }

    pub fn create_context_with_auth_method(auth_method: TdsAuthenticationMethod) -> ClientContext {
        dotenv().ok();
        init_tracing();
        let mut auth_method_map = HashMap::new();

        let factory: Box<dyn CloneableEntraIdTokenFactory> =
            Box::new(DefaultEntraIdTokenFactory {});

        auth_method_map.insert(TdsAuthenticationMethod::ActiveDirectoryDefault, factory);

        let factory: Box<dyn CloneableEntraIdTokenFactory> =
            Box::new(DefaultEntraIdTokenFactory {});

        auth_method_map.insert(
            TdsAuthenticationMethod::ActiveDirectoryManagedIdentity,
            factory.clone_box(),
        );

        let mut context = ClientContext::default();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::On,
            trust_server_certificate: false,
            host_name_in_cert: env::var("CERT_HOST_NAME").ok(),
            server_certificate: None,
        };
        context.tds_authentication_method = auth_method;
        context.auth_method_map = auth_method_map;
        context.connect_timeout = 3600;
        context
    }

    #[tokio::test]
    pub async fn select_1() {
        let access_token = generate_access_token().await;
        let context = create_context_with_accesstoken(access_token);
        let datasource = build_tcp_datasource();
        let provider = TdsConnectionProvider {};
        let connection_result = provider.create_client(context, &datasource, None).await;
        let mut connection = connection_result.unwrap();
        let command = "select 1".to_string();
        connection.execute(command, ()).await.unwrap();

        if connection.on_rows() {
            while let Some(row) = connection.next_row().await.unwrap() {
                for cell in row {
                    print!("{cell:?},");
                }
            }
        }
        connection.close_query().await.unwrap();
    }

    #[tokio::test]
    pub async fn test_authentication_provider() {
        let context =
            create_context_with_auth_method(TdsAuthenticationMethod::ActiveDirectoryDefault);
        let datasource = build_tcp_datasource();
        let provider = TdsConnectionProvider {};
        let connection_result = provider.create_client(context, &datasource, None).await;
        let mut connection = connection_result.unwrap();
        let command = "select 1".to_string();
        connection.execute(command, ()).await.unwrap();

        if connection.on_rows() {
            while let Some(row) = connection.next_row().await.unwrap() {
                for cell in row {
                    print!("{cell:?},");
                }
            }
        }
        connection.close_query().await.unwrap();
    }

    #[derive(Clone)]
    struct DefaultEntraIdTokenFactory {}

    #[async_trait::async_trait]
    impl EntraIdTokenFactory for DefaultEntraIdTokenFactory {
        async fn create_token(
            &self,
            _spn: String,
            _sts_url: String,
            auth_method: TdsAuthenticationMethod,
        ) -> TdsResult<Vec<u8>> {
            let spn = if !_spn.ends_with("/.default") {
                if _spn.ends_with('/') {
                    format!("{_spn}.default")
                } else {
                    format!("{_spn}/.default")
                }
            } else {
                _spn.clone()
            };
            let token =
                generate_access_token_with_sts_and_resource(spn, _sts_url, &auth_method).await?;
            let utf16: Vec<u16> = token.encode_utf16().collect();
            let bytes: Vec<u8> = utf16.iter().flat_map(|u| u.to_le_bytes()).collect();
            Ok(bytes)
        }
    }

    #[tokio::test]
    pub async fn trust_server_cert() {
        let access_token = generate_access_token().await;
        let mut context = create_context_with_accesstoken(access_token);
        context.encryption_options.trust_server_certificate = true;
        let datasource = build_tcp_datasource();
        let provider = TdsConnectionProvider {};
        let connection_result = provider.create_client(context, &datasource, None).await;
        let mut connection = connection_result.unwrap();
        let command = "select 1".to_string();
        connection.execute(command, ()).await.unwrap();

        if connection.on_rows() {
            while let Some(row) = connection.next_row().await.unwrap() {
                for cell in row {
                    print!("{cell:?},");
                }
            }
        }
        connection.close_query().await.unwrap();
    }

    #[tokio::test]
    pub async fn validate_host_name() {
        let context = create_context();
        let workstation_id = context.workstation_id.clone();
        let datasource = format!(
            "tcp:{},{}",
            env::var("DB_HOST").unwrap_or_else(|_| "localhost".to_string()),
            env::var("DB_PORT").unwrap_or_else(|_| "1433".to_string())
        );
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &datasource, None)
            .await
            .unwrap();
        let command =
            "select host_name from sys.dm_exec_sessions where client_interface_name = 'TdsX'"
                .to_string();
        client.execute(command, ()).await.unwrap();
        let col_hostname = get_scalar_value(&mut client).await.unwrap();
        if let Some(column_value) = col_hostname {
            match column_value {
                ColumnValues::String(value) => {
                    assert_eq!(value.to_utf8_string(), workstation_id);
                }
                _ => unreachable!("Expected a string value"),
            }
        } else {
            unreachable!("Expected a string value");
        }
    }

    #[tokio::test]
    pub async fn validate_app_intent_doesnt_cause_problems() {
        let mut context = create_context();
        context.application_intent = ApplicationIntent::ReadOnly;
        let datasource = format!(
            "tcp:{},{}",
            env::var("DB_HOST").unwrap_or_else(|_| "localhost".to_string()),
            env::var("DB_PORT").unwrap_or_else(|_| "1433".to_string())
        );
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &datasource, None)
            .await
            .unwrap();
        let command = "select 1".to_string();
        client.execute(command, ()).await.unwrap();
        let col_hostname = get_scalar_value(&mut client).await.unwrap();
        if let Some(column_value) = col_hostname {
            match column_value {
                ColumnValues::Int(value) => {
                    assert_eq!(value, 1);
                }
                _ => unreachable!("Expected a int value"),
            }
        } else {
            unreachable!("Expected a int value");
        }
    }

    // ── Session Recovery Integration Tests ────────────────────────
    //
    // These tests require a live SQL Server with DB_HOST, DB_USERNAME,
    // and SQL_PASSWORD env vars set. They are excluded from CI by the
    // `not (test(connectivity))` nextest filter.

    mod session_recovery {
        use crate::common::{build_tcp_datasource, create_context, get_scalar_value, init_tracing};
        use mssql_tds::connection::tds_client::ResultSet;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::datatypes::column_values::ColumnValues;

        #[ctor::ctor]
        fn init() {
            init_tracing();
        }

        /// Helper: get the current SPID (session ID) for a connection.
        async fn get_spid(
            client: &mut mssql_tds::connection::tds_client::TdsClient,
        ) -> Result<i16, Box<dyn std::error::Error>> {
            client.execute("SELECT @@SPID".to_string(), ()).await?;
            let value = get_scalar_value(client).await?;
            match value {
                Some(ColumnValues::SmallInt(spid)) => Ok(spid),
                other => Err(format!("Expected SmallInt for @@SPID, got {:?}", other).into()),
            }
        }

        /// Helper: execute a query and drain all results.
        async fn exec_and_drain(
            client: &mut mssql_tds::connection::tds_client::TdsClient,
            query: &str,
        ) -> Result<(), Box<dyn std::error::Error>> {
            client.execute(query.to_string(), ()).await?;
            while client.next_row().await?.is_some() {}
            client.close_query().await?;
            Ok(())
        }

        /// Helper: execute a query and return a single string scalar.
        async fn get_string_scalar(
            client: &mut mssql_tds::connection::tds_client::TdsClient,
            query: &str,
        ) -> Result<String, Box<dyn std::error::Error>> {
            client.execute(query.to_string(), ()).await?;
            let value = get_scalar_value(client).await?;
            match value {
                Some(ColumnValues::String(s)) => Ok(s.to_string()),
                other => Err(format!("Expected String, got {:?}", other).into()),
            }
        }

        // ── Feature Negotiation ───────────────────────────────────────

        /// Verify that session recovery is negotiated when connect_retry_count > 0
        /// (the default). The server must acknowledge feature 0x01 in FEATUREEXTACK.
        #[tokio::test]
        async fn feature_negotiation_enabled_by_default() -> Result<(), Box<dyn std::error::Error>>
        {
            let context = create_context();
            // connect_retry_count defaults to 1, which enables session recovery
            assert!(context.connect_retry_count > 0);

            let provider = TdsConnectionProvider {};
            let client = provider
                .create_client(context, &build_tcp_datasource(), None)
                .await?;

            assert!(
                client.is_session_recovery_enabled(),
                "Server should acknowledge session recovery feature"
            );
            assert_eq!(client.connection_recovery_count(), 0);
            Ok(())
        }

        /// Verify that session recovery is NOT negotiated when connect_retry_count == 0.
        #[tokio::test]
        async fn feature_negotiation_disabled_when_retry_zero()
        -> Result<(), Box<dyn std::error::Error>> {
            let mut context = create_context();
            context.connect_retry_count = 0;

            let provider = TdsConnectionProvider {};
            let client = provider
                .create_client(context, &build_tcp_datasource(), None)
                .await?;

            assert!(
                !client.is_session_recovery_enabled(),
                "Session recovery should not be negotiated when connect_retry_count == 0"
            );
            Ok(())
        }

        // ── Session State Accumulation ────────────────────────────────

        /// Verify that after USE [database], the connection still works (session
        /// state is tracked internally).
        #[tokio::test]
        async fn session_state_tracked_after_use_database() -> Result<(), Box<dyn std::error::Error>>
        {
            if crate::common::capability_missing("use_database") {
                return Ok(());
            }
            let provider = TdsConnectionProvider {};
            let mut client = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;

            // Switch database — generates ENVCHANGE + potentially SESSIONSTATE tokens
            exec_and_drain(&mut client, "USE [tempdb]").await?;

            let db = get_string_scalar(&mut client, "SELECT DB_NAME()").await?;
            assert_eq!(db, "tempdb");

            exec_and_drain(&mut client, "USE [master]").await?;
            let db = get_string_scalar(&mut client, "SELECT DB_NAME()").await?;
            assert_eq!(db, "master");

            Ok(())
        }

        // ── Reconnection After KILL ─────────────────────────────

        /// Kill the connection's SPID from a second connection, then verify that
        /// the next command transparently reconnects and succeeds.
        #[tokio::test]
        async fn transparent_reconnect_after_kill() -> Result<(), Box<dyn std::error::Error>> {
            let provider = TdsConnectionProvider {};
            let mut client = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;

            assert!(client.is_session_recovery_enabled());

            let original_spid = get_spid(&mut client).await?;

            let mut killer = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;
            exec_and_drain(&mut killer, &format!("KILL {}", original_spid)).await?;

            tokio::time::sleep(std::time::Duration::from_millis(500)).await;

            // The query succeeding after the KILL proves the connection was
            // transparently re-established (it would error otherwise). The SPID
            // is deliberately NOT asserted to change: SQL Server recycles SPID
            // numbers, so a recovered session frequently reuses the same one.
            // connection_recovery_count is the reliable signal that a reconnect
            // actually occurred.
            let _ = get_spid(&mut client).await?;

            assert_eq!(
                client.connection_recovery_count(),
                1,
                "Recovery count should be 1 after one reconnection"
            );

            Ok(())
        }

        /// Verify that session state (database context) is restored after reconnection.
        #[tokio::test]
        async fn session_state_restored_after_reconnect() -> Result<(), Box<dyn std::error::Error>>
        {
            if crate::common::capability_missing("use_database") {
                return Ok(());
            }
            let provider = TdsConnectionProvider {};
            let mut client = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;

            exec_and_drain(&mut client, "USE [tempdb]").await?;
            let db_before = get_string_scalar(&mut client, "SELECT DB_NAME()").await?;
            assert_eq!(db_before, "tempdb");

            let original_spid = get_spid(&mut client).await?;
            let mut killer = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;
            exec_and_drain(&mut killer, &format!("KILL {}", original_spid)).await?;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;

            let db_after = get_string_scalar(&mut client, "SELECT DB_NAME()").await?;
            assert_eq!(
                db_after, "tempdb",
                "Database context should be restored to tempdb after reconnection"
            );
            assert_eq!(client.connection_recovery_count(), 1);

            Ok(())
        }

        /// Verify that multiple successive recoveries work and the count increments.
        #[tokio::test]
        async fn multiple_recoveries_increment_count() -> Result<(), Box<dyn std::error::Error>> {
            let provider = TdsConnectionProvider {};
            let mut client = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;

            for expected_count in 1..=2u32 {
                let spid = get_spid(&mut client).await?;

                let mut killer = provider
                    .create_client(create_context(), &build_tcp_datasource(), None)
                    .await?;
                exec_and_drain(&mut killer, &format!("KILL {}", spid)).await?;
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;

                exec_and_drain(&mut client, "SELECT 1").await?;
                assert_eq!(client.connection_recovery_count(), expected_count);
            }

            Ok(())
        }

        // ── Prepared-Handle Invalidation Across Reconnect ─────────────

        /// A prepared-statement handle belongs to the session that created it.
        /// After a transparent reconnect the server-side handle is gone, so
        /// reusing it via `sp_execute` fails with error 8179 ("Could not find
        /// prepared statement with handle"), while a fresh `sp_prepexec` on the
        /// recovered session succeeds.
        ///
        /// This is the hazard the ODBC layer's epoch gate (`plan_execution`)
        /// prevents: it stamps each handle with the recovery count and
        /// re-prepares instead of reusing a handle from a superseded session.
        /// Recovery is caller-owned here — we drive it via `check_and_reconnect`,
        /// exactly as `SQLExecute` does, and the RPCs never self-recover.
        #[tokio::test]
        async fn stale_prepared_handle_after_reconnect_is_invalidated()
        -> Result<(), Box<dyn std::error::Error>> {
            use mssql_tds::connection::tds_client::ResultSet;
            use mssql_tds::datatypes::sqltypes::SqlType;
            use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};

            let make_param = || {
                RpcParameter::new(
                    Some("@P1".to_string()),
                    StatusFlags::NONE,
                    SqlType::Int(Some(7)),
                )
            };

            let provider = TdsConnectionProvider {};
            let mut client = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;
            assert!(
                client.is_session_recovery_enabled(),
                "session recovery must be negotiated for this scenario"
            );

            // Prepare + execute "SELECT @P1" and capture the server-side handle.
            let mut orphan = None;
            let (statement_id, _) = client
                .execute_sp_prepexec_for_test(
                    "SELECT @P1".to_string(),
                    vec![make_param()],
                    &mut orphan,
                    (),
                )
                .await?;
            while client.next_row().await?.is_some() {}
            client.advance().await?;
            let handle = client
                .prepared_handle_for_test(statement_id)
                .expect("sp_prepexec should surface the @handle during drain");
            assert!(handle > 0);

            // Kill the owning session from a second connection, then force
            // recovery through the caller-owned entry point.
            let spid = get_spid(&mut client).await?;
            let mut killer = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;
            exec_and_drain(&mut killer, &format!("KILL {}", spid)).await?;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;

            client.check_and_reconnect_for_test(None, None).await?;
            assert_eq!(
                client.connection_recovery_count(),
                1,
                "connection should have reconnected exactly once"
            );

            // Reusing the pre-reconnect handle must fail: it lived in the dead
            // session, so the new session rejects it with error 8179. The
            // reconnect dropped the client's entry, so re-seed it to get the
            // stale handle back onto the wire.
            assert_eq!(
                client.prepared_handle_for_test(statement_id),
                None,
                "reconnect must drop the dead session's handle"
            );
            let stale = client.register_prepared_handle_for_test(handle);
            let reuse = client
                .execute_sp_execute_for_test(stale, None, Some(vec![make_param()]), ())
                .await;
            let err = reuse.expect_err("sp_execute on a superseded-session handle must fail");
            assert!(
                err.to_string()
                    .to_lowercase()
                    .contains("prepared statement"),
                "expected a 'could not find prepared statement' (8179) error, got: {err}"
            );

            // A fresh prepare on the recovered session works — the statement
            // remains usable once the caller re-prepares.
            let mut orphan = None;
            client
                .execute_sp_prepexec_for_test(
                    "SELECT @P1".to_string(),
                    vec![make_param()],
                    &mut orphan,
                    (),
                )
                .await?;
            Ok(())
        }

        /// The managed API's headline guarantee, and the counterpart to the raw
        /// test above: re-executing the *same* `PreparedStatement` after the
        /// session died transparently reconnects, re-prepares against the new
        /// session, and returns the right value — with no caller step at all.
        #[tokio::test]
        async fn execute_prepared_reprepares_transparently_after_reconnect()
        -> Result<(), Box<dyn std::error::Error>> {
            use mssql_tds::connection::tds_client::PreparedStatement;
            use mssql_tds::datatypes::sqltypes::SqlType;
            use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};

            let make_param = || {
                RpcParameter::new(
                    Some("@P1".to_string()),
                    StatusFlags::NONE,
                    SqlType::Int(Some(7)),
                )
            };

            let provider = TdsConnectionProvider {};
            let mut client = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;
            assert!(
                client.is_session_recovery_enabled(),
                "session recovery must be negotiated for this scenario"
            );

            let mut statement = PreparedStatement::new("SELECT @P1");
            let mut orphaned = None;

            client
                .execute_prepared(&mut statement, vec![make_param()], &mut orphaned, ())
                .await?;
            let value = get_scalar_value(&mut client).await?;
            assert!(matches!(value, Some(ColumnValues::Int(7))));
            let first_id = statement
                .id()
                .expect("the first execute must materialize the statement");

            // Kill the owning session; the handle behind `first_id` dies with it.
            let spid = get_spid(&mut client).await?;
            let mut killer = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;
            exec_and_drain(&mut killer, &format!("KILL {}", spid)).await?;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;

            client
                .execute_prepared(&mut statement, vec![make_param()], &mut orphaned, ())
                .await?;
            let value = get_scalar_value(&mut client).await?;
            assert!(
                matches!(value, Some(ColumnValues::Int(7))),
                "the same statement must re-prepare and return its value, got {value:?}"
            );

            assert_eq!(
                client.connection_recovery_count(),
                1,
                "the execute should have recovered the connection itself"
            );
            assert_ne!(
                statement.id(),
                Some(first_id),
                "re-preparing must issue a new identity, not reuse the dead session's"
            );

            Ok(())
        }

        // ── Recovery Blocked by Transaction ───────────────────────────

        /// When a transaction is active and the connection is killed, recovery
        /// should fail because is_recovery_possible() returns false.
        #[tokio::test]
        async fn recovery_blocked_during_transaction() -> Result<(), Box<dyn std::error::Error>> {
            use mssql_tds::message::transaction_management::TransactionIsolationLevel;

            let provider = TdsConnectionProvider {};
            let mut client = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;

            client
                .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                .await?;

            let spid = get_spid(&mut client).await?;

            let mut killer = provider
                .create_client(create_context(), &build_tcp_datasource(), None)
                .await?;
            exec_and_drain(&mut killer, &format!("KILL {}", spid)).await?;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;

            let result = client.execute("SELECT 1".to_string(), ()).await;
            assert!(
                result.is_err(),
                "Should fail when connection is dead and transaction is active"
            );

            Ok(())
        }

        // ── Connection Open Retry ────────────────────────────────────

        /// Verify that connection to an unreachable host eventually fails with
        /// a timeout error (not instant), confirming retry logic runs.
        #[tokio::test]
        async fn connection_open_retry_with_unreachable_host()
        -> Result<(), Box<dyn std::error::Error>> {
            let mut context = create_context();
            context.connect_retry_count = 1;
            context.connect_retry_interval = 1;
            context.connect_timeout = 5;

            let provider = TdsConnectionProvider {};
            let start = std::time::Instant::now();
            let result = provider
                .create_client(context, "tcp:192.0.2.1,1433", None)
                .await;
            let elapsed = start.elapsed();

            assert!(
                result.is_err(),
                "Connection to unreachable host should fail"
            );
            assert!(
                elapsed.as_secs() >= 1,
                "Should have retried at least once (elapsed: {:?})",
                elapsed
            );

            Ok(())
        }
    }
}
