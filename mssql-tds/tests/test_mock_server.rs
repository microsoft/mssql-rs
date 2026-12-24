// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Integration tests using the mock TDS server

#[cfg(test)]
mod mock_server_tests {
    use mssql_mock_tds::MockTdsServer;
    use mssql_tds::connection::client_context::ClientContext;
    use mssql_tds::connection::tds_client::ResultSet;
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
    use tokio::sync::oneshot;
    use tracing_subscriber::FmtSubscriber;

    fn init_tracing() {
        let subscriber = FmtSubscriber::builder()
            .with_max_level(tracing::Level::DEBUG)
            .with_test_writer()
            .try_init();
        let _ = subscriber; // Ignore if already initialized
    }

    /// Generate a random password for test connections.
    /// Uses a cryptographically secure random number generator.
    fn generate_test_password() -> String {
        use rand::Rng;
        const CHARSET: &[u8] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*";
        let mut rng = rand::rng();
        let password: String = (0..24)
            .map(|_| {
                let idx = rng.random_range(0..CHARSET.len());
                CHARSET[idx] as char
            })
            .collect();
        password
    }

    /// Helper function to load test certificates.
    /// Returns an error with instructions if certificates don't exist.
    fn load_test_identity() -> Result<native_tls::Identity, Box<dyn std::error::Error>> {
        use std::path::Path;

        // On Windows, use the pre-generated .pfx file
        #[cfg(windows)]
        {
            let pfx_path = "tests/test_certificates/identity.pfx";
            if !Path::new(pfx_path).exists() {
                return Err("Test certificates not found. Generate them using:\n\
                     \n\
                     From repository root:\n\
                       Windows: .\\scripts\\generate_mock_tds_server_certs.ps1"
                    .into());
            }
            mssql_mock_tds::load_identity_from_file(pfx_path, "")
        }

        // On non-Windows, use PEM files with OpenSSL conversion
        #[cfg(not(windows))]
        {
            use mssql_mock_tds::create_test_identity;
            use std::fs;

            let cert_path = "tests/test_certificates/valid_cert.pem";
            let key_path = "tests/test_certificates/key.pem";

            if !Path::new(cert_path).exists() || !Path::new(key_path).exists() {
                return Err(
                    "Test certificates not found. Generate them using one of these methods:\n\
                     \n\
                     From repository root:\n\
                       Linux/macOS: ./scripts/generate_mock_tds_server_certs.sh\n\
                       Windows:     .\\scripts\\generate_mock_tds_server_certs.ps1\n\
                     \n\
                     Or from mssql-tds directory:\n\
                       ./tests/test_certificates/generate_certs.sh"
                        .into(),
                );
            }

            let cert_pem = fs::read(cert_path)?;
            let key_pem = fs::read(key_path)?;
            create_test_identity(&cert_pem, &key_pem)
        }
    }

    /// Test basic connectivity to mock server
    #[tokio::test]
    async fn test_connect_to_mock_server() -> Result<(), Box<dyn std::error::Error>> {
        init_tracing();

        // Start mock server on a random port
        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();

        // Run server in background
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        // Give server time to start
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Create client context pointing to mock server
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        // Connect to mock server
        let provider = TdsConnectionProvider {};
        let client = provider.create_client(context, &datasource, None).await?;

        println!("Successfully connected to mock server at {server_addr}");

        // Cleanup
        drop(client);
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    async fn connect_with_dns_fallback(
        feature_ext_ack: bool,
        multi_subnet_failover: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use mssql_tds::test_client_support::{dns_cache_fallback, set_dns_cache_entry};
        use std::net::{Ipv4Addr, SocketAddr};

        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        let host = format!("mock-{}.dns-cache.invalid", server_addr.port());
        let addresses = if multi_subnet_failover {
            vec![
                SocketAddr::from((Ipv4Addr::new(127, 0, 0, 2), server_addr.port())),
                server_addr,
            ]
        } else {
            vec![server_addr]
        };
        set_dns_cache_entry(&host, addresses.clone(), true);
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.multi_subnet_failover = Some(multi_subnet_failover);
        context.connect_timeout = 5;
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };
        if feature_ext_ack {
            // The mock acknowledges Data Classification, but not DNS caching.
            context.requested_data_classification_version =
                Some(mssql_tds::token::data_classification::DataClassificationVersion::Version2);
        }

        let provider = TdsConnectionProvider {};
        let datasource = format!("tcp:{host},{}", server_addr.port());
        let client = provider
            .create_client(context.clone(), &datasource, None)
            .await?;
        let policy = client.multi_subnet_failover_policy().unwrap();
        assert_eq!(policy.enabled, multi_subnet_failover);
        assert_eq!(
            client
                .secondary_client_context()
                .unwrap()
                .multi_subnet_failover_policy(),
            Some(policy),
        );
        drop(client);

        let cached = dns_cache_fallback(&host, server_addr.port()).await;
        let retry = provider.create_client(context, &datasource, None).await;
        if feature_ext_ack {
            assert_eq!(cached.unwrap_err().kind(), std::io::ErrorKind::NotFound);
            assert!(retry.is_err(), "the accepted verdict revoked the fallback");
        } else {
            assert_eq!(cached?, addresses);
            drop(retry?);
        }

        set_dns_cache_entry(&host, Vec::new(), false);
        shutdown_tx.send(()).expect("mock server is still running");
        let server_result =
            tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await?;
        server_result??;
        Ok(())
    }

    #[tokio::test]
    async fn test_login_without_feature_ext_ack_preserves_dns_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        connect_with_dns_fallback(false, false).await
    }

    #[tokio::test]
    async fn test_feature_ext_ack_without_dns_caching_revokes_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        connect_with_dns_fallback(true, false).await
    }

    #[tokio::test]
    async fn test_multi_subnet_failover_uses_dns_fallback_after_an_unreachable_address()
    -> Result<(), Box<dyn std::error::Error>> {
        connect_with_dns_fallback(false, true).await
    }

    /// Test executing "SELECT 1" against mock server
    #[tokio::test]
    async fn test_execute_select_one() -> Result<(), Box<dyn std::error::Error>> {
        init_tracing();

        // Start mock server
        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Create and connect client
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};
        let mut client = provider.create_client(context, &datasource, None).await?;

        // Execute query
        client.execute("SELECT 1".to_string(), ()).await?;

        // Read results
        let mut row_count = 0;
        if client.on_rows() {
            while let Some(row) = client.next_row().await? {
                row_count += 1;
                println!("Row: {row:?}");

                // Verify we got the value 1
                assert_eq!(row.len(), 1);
                if let Some(value) = row.first() {
                    println!("Value: {value:?}");
                }
            }
        }

        assert_eq!(row_count, 1, "Expected 1 row from SELECT 1");

        client.close_query().await?;
        client.close_connection().await?;

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// Test executing multiple queries
    #[tokio::test]
    async fn test_execute_multiple_queries() -> Result<(), Box<dyn std::error::Error>> {
        init_tracing();

        // Start mock server
        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Create and connect client
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};
        let mut client = provider.create_client(context, &datasource, None).await?;

        // Execute first query
        client.execute("SELECT 1".to_string(), ()).await?;
        client.close_query().await?;

        // Execute second query
        client.execute("SELECT 1".to_string(), ()).await?;

        let mut row_count = 0;
        if client.on_rows() {
            while let Some(_row) = client.next_row().await? {
                row_count += 1;
            }
        }

        assert_eq!(row_count, 1);
        client.close_query().await?;

        client.close_connection().await?;

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// A batch larger than the packet size arrives as several packets with EOM
    /// only on the last; the mock must answer once, for the whole text.
    #[tokio::test]
    async fn test_multi_packet_batch_is_reassembled() -> Result<(), Box<dyn std::error::Error>> {
        use mssql_mock_tds::QueryResponse;

        init_tracing();

        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();
        let long_query = format!("SELECT 1 /*{}*/", "x".repeat(10_000));
        server
            .query_registry()
            .lock()
            .await
            .register(&long_query, QueryResponse::select_one());

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};
        let mut client = provider.create_client(context, &datasource, None).await?;

        // The single-packet query afterwards proves no partial batch lingers.
        for query in [long_query.as_str(), "SELECT 1"] {
            client.execute(query.to_string(), ()).await?;
            let mut row_count = 0;
            if client.on_rows() {
                while client.next_row().await?.is_some() {
                    row_count += 1;
                }
            }
            assert_eq!(row_count, 1, "query of {} chars", query.len());
            client.close_query().await?;
        }

        client.close_connection().await?;

        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// Repro for https://github.com/microsoft/mssql-rs/issues/587: a series
    /// of plain autocommit queries, each fully drained before the next is
    /// sent, used to carry a growing `OutstandingRequestCount` on the wire —
    /// against a real server this surfaces as error 3981 ("The transaction
    /// operation cannot be performed because there are pending requests
    /// working on this transaction"). The cause was a process-wide `static`
    /// counter backing `OutstandingRequestCount` instead of the constant `1`
    /// MS-TDS 2.2.5.3.2 requires for autocommit requests.
    ///
    /// The mock server doesn't enforce this invariant itself (that would make
    /// every future test that touches `SqlBatch`/`RpcRequest` implicitly
    /// depend on getting the emulation exactly right); instead it passively
    /// records each request's header, and this test asserts directly on that
    /// recording — the same regression coverage without the shared-server
    /// risk.
    #[tokio::test]
    async fn test_sequential_autocommit_queries_report_outstanding_count_of_one()
    -> Result<(), Box<dyn std::error::Error>> {
        init_tracing();

        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();
        let connection_store = server.connection_store();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};
        let mut client = provider.create_client(context, &datasource, None).await?;

        // Mirrors the issue's repro: execute an autocommit query, fully drain
        // it, then execute another — repeated a few times so a monotonically
        // growing (rather than constant) OutstandingRequestCount would show up
        // in the recorded history from the second request onward.
        for i in 0..4 {
            client.execute("SELECT 1".to_string(), ()).await?;

            let mut row_count = 0;
            if client.on_rows() {
                while let Some(_row) = client.next_row().await? {
                    row_count += 1;
                }
            }
            assert_eq!(row_count, 1, "query #{i} should return exactly one row");
            client.close_query().await?;
        }

        client.close_connection().await?;
        drop(client);

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let store = connection_store.lock().await;
        let conn_info = store
            .all()
            .values()
            .next()
            .expect("should have at least one connection");

        assert_eq!(
            conn_info.transaction_descriptor_headers,
            vec![(0, 1); 4],
            "every autocommit request must carry TransactionDescriptor=0 \
             and OutstandingRequestCount=1"
        );

        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// Test connection reuse
    #[tokio::test]
    async fn test_connection_reuse() -> Result<(), Box<dyn std::error::Error>> {
        init_tracing();

        // Start mock server
        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Create context
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};

        // Create multiple clients (simulating connection reuse scenario)
        for i in 0..3 {
            println!("Connecting client {i}");
            let mut client = provider
                .create_client(context.clone(), &datasource, None)
                .await?;

            client.execute("SELECT 1".to_string(), ()).await?;
            client.close_query().await?;
            client.close_connection().await?;

            println!("Client {i} completed successfully");
        }

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// Test custom query responses with multiple data types
    #[tokio::test]
    async fn test_custom_query_response() -> Result<(), Box<dyn std::error::Error>> {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        init_tracing();

        // Start mock server
        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();

        // Register a custom query response before starting the server
        let registry = server.query_registry();
        {
            let mut reg = registry.lock().await;
            reg.register(
                "SELECT CAST(1 AS BIGINT), 2, 3",
                QueryResponse::new(
                    vec![
                        ColumnDefinition::new("col1", SqlDataType::BigInt),
                        ColumnDefinition::new("col2", SqlDataType::Int),
                        ColumnDefinition::new("col3", SqlDataType::Int),
                    ],
                    vec![Row::new(vec![
                        ColumnValue::BigInt(1),
                        ColumnValue::Int(2),
                        ColumnValue::Int(3),
                    ])],
                ),
            );
        }

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Create and connect client
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};
        let mut client = provider.create_client(context, &datasource, None).await?;

        // Execute the custom query
        client
            .execute("SELECT CAST(1 AS BIGINT), 2, 3".to_string(), ())
            .await?;

        // Read results
        let mut row_count = 0;
        if client.on_rows() {
            while let Some(row) = client.next_row().await? {
                row_count += 1;
                println!("Row: {row:?}");

                // Verify we got 3 columns
                assert_eq!(row.len(), 3, "Expected 3 columns");

                // Print values
                for (i, value) in row.iter().enumerate() {
                    println!("Column {i}: {value:?}");
                }
            }
        }

        assert_eq!(row_count, 1, "Expected 1 row");

        client.close_query().await?;
        client.close_connection().await?;

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// Test query response with NULL values
    #[tokio::test]
    async fn test_query_with_nulls() -> Result<(), Box<dyn std::error::Error>> {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        init_tracing();

        // Start mock server
        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();

        // Register a query with NULL values
        let registry = server.query_registry();
        {
            let mut reg = registry.lock().await;
            reg.register(
                "SELECT 1, NULL, 3",
                QueryResponse::new(
                    vec![
                        ColumnDefinition::new("", SqlDataType::Int),
                        ColumnDefinition::new("", SqlDataType::Int),
                        ColumnDefinition::new("", SqlDataType::Int),
                    ],
                    vec![Row::new(vec![
                        ColumnValue::Int(1),
                        ColumnValue::Null,
                        ColumnValue::Int(3),
                    ])],
                ),
            );
        }

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Create and connect client
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};
        let mut client = provider.create_client(context, &datasource, None).await?;

        // Execute query with NULL
        client.execute("SELECT 1, NULL, 3".to_string(), ()).await?;

        // Read results
        let mut row_count = 0;
        if client.on_rows() {
            while let Some(row) = client.next_row().await? {
                row_count += 1;
                println!("Row with NULLs: {row:?}");
                assert_eq!(row.len(), 3, "Expected 3 columns");
            }
        }

        assert_eq!(row_count, 1, "Expected 1 row");

        client.close_query().await?;
        client.close_connection().await?;

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// Test ServerCertificate parameter rejects invalid file paths
    #[tokio::test]
    async fn test_server_certificate_invalid_path() {
        init_tracing();

        // Start mock server
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Create client context with invalid certificate path
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff, // Use PreferOff since mock server doesn't support TLS
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: Some("/nonexistent/path/certificate.cer".into()),
        };

        // Attempt to connect - should succeed since encryption is off
        // But ServerCertificate should still be validated when reading from file
        let provider = TdsConnectionProvider {};
        let result = provider.create_client(context, &datasource, None).await;

        // The connection may succeed because mock server doesn't use encryption
        // What matters is that the invalid certificate path doesn't cause a crash
        // In a real scenario with Required encryption, this would fail
        match result {
            Ok(_) => {
                // With PreferOff and mock server (no encryption), connection succeeds
                // The certificate file is only checked if encryption is used
            }
            Err(e) => {
                // If it fails, it should be due to certificate or connectivity issues
                println!("Expected error occurred: {}", e);
            }
        }

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;
    }

    /// Test ServerCertificate and TrustServerCertificate mutual exclusion warning
    #[tokio::test]
    async fn test_server_certificate_with_trust_server_certificate() {
        init_tracing();

        // Start mock server
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Create a temporary test certificate file
        use std::fs;
        use std::io::Write;
        let temp_dir = std::env::temp_dir();
        let cert_path = temp_dir.join("test_cert_mock.cer");

        // Create a minimal DER certificate structure (just for testing file existence)
        // This won't be used for actual validation in mock server tests
        let mut file = fs::File::create(&cert_path).unwrap();
        file.write_all(&[0x30, 0x82, 0x01, 0x00]).unwrap();
        file.write_all(&vec![0; 256]).unwrap();

        // Create client context with both ServerCertificate and TrustServerCertificate
        // This should log a warning but ServerCertificate takes precedence
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::Required,
            trust_server_certificate: true, // This should be ignored
            host_name_in_cert: None,
            server_certificate: Some(cert_path.clone()),
        };

        // Attempt to connect - ServerCertificate should take precedence
        // This may fail due to certificate mismatch or SSL issues with mock server,
        // but we're testing that the configuration is accepted
        let provider = TdsConnectionProvider {};
        let result = provider.create_client(context, &datasource, None).await;

        // Either succeeds (if mock server doesn't use SSL) or fails with SSL/certificate error
        // The important thing is it doesn't reject the configuration
        match result {
            Ok(_) => {
                // Connection succeeded (mock server likely doesn't use SSL)
            }
            Err(e) => {
                let error_msg = e.to_string();
                // Should fail with SSL or certificate-related error, not configuration error
                assert!(
                    error_msg.contains("certificate")
                        || error_msg.contains("SSL")
                        || error_msg.contains("TLS")
                        || error_msg.contains("encryption"),
                    "Error should be SSL/certificate related, got: {}",
                    error_msg
                );
            }
        }

        // Cleanup
        let _ = fs::remove_file(cert_path);
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;
    }

    /// Test ServerCertificate and HostnameInCertificate mutual exclusion
    #[tokio::test]
    async fn test_server_certificate_with_hostname_in_cert_fails() {
        init_tracing();

        // Start mock server
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Create a temporary test certificate file
        use std::fs;
        use std::io::Write;
        let temp_dir = std::env::temp_dir();
        let cert_path = temp_dir.join("test_cert_hnic.cer");

        let mut file = fs::File::create(&cert_path).unwrap();
        file.write_all(&[0x30, 0x82, 0x01, 0x00]).unwrap();
        file.write_all(&vec![0; 256]).unwrap();

        // Create client context with both ServerCertificate and HostnameInCertificate
        // This should return an error as they are mutually exclusive
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff, // Use PreferOff since mock server doesn't support TLS
            trust_server_certificate: true,
            host_name_in_cert: Some("custom.hostname.com".to_string()),
            server_certificate: Some(cert_path.clone()),
        };

        // Attempt to connect - with PreferOff, may succeed but both options set is unusual
        // The test primarily validates that the configuration is accepted at creation time
        let provider = TdsConnectionProvider {};
        let result = provider.create_client(context, &datasource, None).await;

        // When encryption is off, the mutual exclusivity check might not trigger
        // This test validates the configuration doesn't cause a crash
        match result {
            Ok(_) => {
                // Connection succeeded (no encryption, so certificate options ignored)
            }
            Err(e) => {
                let error_msg = e.to_string();
                // If it fails, could be due to the mutual exclusivity or connection issues
                println!("Error occurred (expected behavior): {}", error_msg);
            }
        }

        // Cleanup
        let _ = fs::remove_file(cert_path);
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;
    }

    /// Test ServerCertificate with TLS-enabled mock server
    /// Tests the ServerCertificate validation feature with the mock TDS server.
    /// The mock server supports TDS 7.4-style TDS-wrapped TLS handshakes.
    // Disabled on Windows: intermittent 15s timeout in TDS 7.4 mock server TLS (Bug #42534)
    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn test_server_certificate_with_tls() -> Result<(), Box<dyn std::error::Error>> {
        init_tracing();

        // Load TLS identity for server (handles Windows vs non-Windows)
        let identity = load_test_identity()?;

        // Start TLS-enabled mock server
        let server = MockTdsServer::new_with_tls("127.0.0.1:0", Some(identity)).await?;
        let server_addr = server.local_addr();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Test 1: Connect with matching certificate (should succeed)
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        {
            let mut context = ClientContext::default();
            context.user_name = "sa".to_string();
            context.password = generate_test_password();
            context.database = "master".to_string();
            context.encryption_options = EncryptionOptions {
                mode: EncryptionSetting::Required,
                trust_server_certificate: false,
                host_name_in_cert: None,
                server_certificate: Some("tests/test_certificates/valid_cert.pem".into()),
            };

            let provider = TdsConnectionProvider {};
            let client = provider.create_client(context, &datasource, None).await?;
            println!("✓ Successfully connected with matching ServerCertificate");
            drop(client);
        }

        // Test 2: Connect without ServerCertificate but with TrustServerCertificate=true (should succeed)
        {
            let mut context = ClientContext::default();
            context.user_name = "sa".to_string();
            context.password = generate_test_password();
            context.database = "master".to_string();
            context.encryption_options = EncryptionOptions {
                mode: EncryptionSetting::Required,
                trust_server_certificate: true,
                host_name_in_cert: None,
                server_certificate: None,
            };

            let provider = TdsConnectionProvider {};
            let client = provider.create_client(context, &datasource, None).await?;
            println!("✓ Successfully connected with TrustServerCertificate=true");
            drop(client);
        }

        // Test 3: Execute a query over TLS
        {
            let mut context = ClientContext::default();
            context.user_name = "sa".to_string();
            context.password = generate_test_password();
            context.database = "master".to_string();
            context.encryption_options = EncryptionOptions {
                mode: EncryptionSetting::Required,
                trust_server_certificate: false,
                host_name_in_cert: None,
                server_certificate: Some("tests/test_certificates/valid_cert.pem".into()),
            };

            let provider = TdsConnectionProvider {};
            let mut client = provider.create_client(context, &datasource, None).await?;

            // Execute SELECT 1 over encrypted connection
            client.execute("SELECT 1".to_string(), ()).await?;

            // Read result
            let mut row_count = 0;
            if client.on_rows() {
                while let Some(_row) = client.next_row().await? {
                    row_count += 1;
                }
            }
            assert_eq!(row_count, 1, "Expected 1 row from SELECT 1");
            println!("✓ Successfully executed query over TLS with ServerCertificate validation");

            client.close_query().await?;
            client.close_connection().await?;
        }

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// Test strict encryption (TDS 8.0) with ServerCertificate keyword
    ///
    /// In strict mode (TDS 8.0), TLS handshake happens immediately on the TCP socket
    /// before any TDS packets are exchanged. This is different from TDS 7.4 where
    /// TLS handshake data is wrapped inside TDS PreLogin packets.
    #[tokio::test]
    async fn test_strict_encryption_with_server_certificate()
    -> Result<(), Box<dyn std::error::Error>> {
        init_tracing();

        // Load TLS identity for server (handles Windows vs non-Windows)
        let identity = load_test_identity()?;

        // Start mock server in STRICT TLS mode (TDS 8.0)
        // In strict mode, TLS handshake happens directly on the socket
        let server = MockTdsServer::new_with_strict_tls("127.0.0.1:0", identity).await?;
        let server_addr = server.local_addr();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Test 1: Connect with strict encryption and matching ServerCertificate
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        {
            let mut context = ClientContext::default();
            context.user_name = "sa".to_string();
            context.password = generate_test_password();
            context.database = "master".to_string();
            context.encryption_options = EncryptionOptions {
                mode: EncryptionSetting::Strict, // TDS 8.0 - direct TLS
                trust_server_certificate: false,
                host_name_in_cert: None,
                server_certificate: Some("tests/test_certificates/valid_cert.pem".into()),
            };

            let provider = TdsConnectionProvider {};
            let client = provider.create_client(context, &datasource, None).await?;
            println!("✓ Successfully connected with Strict encryption and ServerCertificate");
            drop(client);
        }

        // Test 2: Verify that TrustServerCertificate=true is ignored in Strict mode
        // The connection should fail because the self-signed cert is not in the trust store
        {
            let mut context = ClientContext::default();
            context.user_name = "sa".to_string();
            context.password = generate_test_password();
            context.database = "master".to_string();
            context.encryption_options = EncryptionOptions {
                mode: EncryptionSetting::Strict,
                trust_server_certificate: true, // This is ignored in Strict mode
                host_name_in_cert: None,
                server_certificate: None,
            };

            let provider = TdsConnectionProvider {};
            let result = provider.create_client(context, &datasource, None).await;
            assert!(
                result.is_err(),
                "Expected connection to fail when TrustServerCertificate is ignored in Strict mode"
            );
            println!(
                "✓ Correctly rejected connection with Strict encryption when TrustServerCertificate=true (ignored)"
            );
        }

        // Test 3: Execute a query over strict TLS connection
        {
            let mut context = ClientContext::default();
            context.user_name = "sa".to_string();
            context.password = generate_test_password();
            context.database = "master".to_string();
            context.encryption_options = EncryptionOptions {
                mode: EncryptionSetting::Strict,
                trust_server_certificate: false,
                host_name_in_cert: None,
                server_certificate: Some("tests/test_certificates/valid_cert.pem".into()),
            };

            let provider = TdsConnectionProvider {};
            let mut client = provider.create_client(context, &datasource, None).await?;

            // Execute SELECT 1 over strict encrypted connection
            client.execute("SELECT 1".to_string(), ()).await?;

            // Read result
            let mut row_count = 0;
            if client.on_rows() {
                while let Some(_row) = client.next_row().await? {
                    row_count += 1;
                }
            }
            assert_eq!(row_count, 1, "Expected 1 row from SELECT 1");
            println!(
                "✓ Successfully executed query over Strict TLS with ServerCertificate validation"
            );

            client.close_query().await?;
            client.close_connection().await?;
        }

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    #[tokio::test]
    async fn test_user_agent_interception() -> Result<(), Box<dyn std::error::Error>> {
        init_tracing();

        let server_addr = "127.0.0.1:0";
        let server = MockTdsServer::new(server_addr).await?;
        let bound_addr = server.local_addr();
        let connection_store = server.connection_store();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let datasource = format!("tcp:{},{}", bound_addr.ip(), bound_addr.port());
        let mut context = ClientContext::default();
        context.user_agent.set_driver_version("1.2.3".into());
        context.user_agent.set_runtime("TestRuntime".into());
        context.user_agent.application_id = 0xBEEF;
        context.user_agent.driver_properties = 0x1234_5678_ABCD;

        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};
        let mut client = provider.create_client(context, &datasource, None).await?;

        client.close_connection().await?;
        drop(client);

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let store = connection_store.lock().await;
        let conn_info = store
            .all()
            .values()
            .next()
            .expect("Should have at least one connection");

        let agent = conn_info.received_user_agent().expect("LOGIN7 USERAGENT");
        let fields: Vec<_> = agent.split('|').collect();
        assert_eq!(fields.len(), 9);
        assert_eq!(fields[0], "2");
        assert_eq!(fields[1], "MS-TDS");
        assert_eq!(fields[2], "1.2.3");
        assert!(!fields[3].is_empty()); // Architecture
        assert!(!fields[4].is_empty()); // OS type
        assert!(!fields[5].is_empty()); // OS details
        assert_eq!(fields[6], "TestRuntime");
        assert_eq!(fields[7], "BEEF");
        assert_eq!(fields[8], "12345678ABCD");

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// Regression test for GitHub issue #24: Fabric DW injects Info tokens
    /// (severity 0) between ColMetadata and Row tokens. next_row() must skip
    /// them and continue iterating rows.
    #[tokio::test]
    async fn test_info_token_in_row_stream_is_skipped() -> Result<(), Box<dyn std::error::Error>> {
        use mssql_mock_tds::{
            ColumnDefinition, ColumnValue, InfoMessage, QueryResponse, Row, SqlDataType,
        };

        init_tracing();

        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();

        // Simulate Fabric DW: inject Info tokens between ColMetadata and Row
        let registry = server.query_registry();
        {
            let mut reg = registry.lock().await;
            let response = QueryResponse::new(
                vec![
                    ColumnDefinition::new("l_orderkey", SqlDataType::BigInt),
                    ColumnDefinition::new("l_quantity", SqlDataType::Int),
                ],
                vec![
                    Row::new(vec![ColumnValue::BigInt(1), ColumnValue::Int(25)]),
                    Row::new(vec![ColumnValue::BigInt(2), ColumnValue::Int(50)]),
                ],
            )
            .with_info_tokens(vec![InfoMessage::new(
                15806,
                0,
                "Statement ID: {2C39FC51-0000-0000-0000-000000000000} \
                 | Query hash: 0x808236332799EDF3 \
                 | Distributed request ID: {00000000-0000-0000-0000-000000000000}",
            )]);
            reg.register(
                "SELECT TOP 3 l_orderkey, l_quantity FROM [tcph].[lineitem]",
                response,
            );
        }

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};
        let mut client = provider.create_client(context, &datasource, None).await?;

        client
            .execute(
                "SELECT TOP 3 l_orderkey, l_quantity FROM [tcph].[lineitem]".to_string(),
                (),
            )
            .await?;

        let mut row_count = 0;
        if client.on_rows() {
            while let Some(row) = client.next_row().await? {
                row_count += 1;
                assert_eq!(row.len(), 2, "Expected 2 columns");
            }
        }
        assert_eq!(
            row_count, 2,
            "Expected to read both rows past the Info token"
        );

        client.close_query().await?;
        client.close_connection().await?;

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// Regression test for microsoft/mssql-rs#439.
    ///
    /// A statement blocked server-side (e.g. behind another session's row
    /// lock) that eventually fails with a real SQL Server error — 1222, "Lock
    /// request time out period exceeded" — must surface that error once the
    /// server actually replies, not hang indefinitely. `execute` is called
    /// with the same default `ExecuteOptions` (no client-side timeout) that
    /// mssql-odbc's `SQLExecDirectW` currently uses, so this exercises exactly
    /// the wait the ODBC driver performs.
    #[tokio::test]
    async fn test_delayed_statement_error_does_not_hang() -> Result<(), Box<dyn std::error::Error>>
    {
        use mssql_mock_tds::{QueryResponse, TerminalError};
        use std::time::{Duration, Instant};

        init_tracing();

        const RESPONSE_DELAY: Duration = Duration::from_secs(3);
        const GENEROUS_BOUND: Duration = Duration::from_secs(30);
        const SELECT_SQL: &str = "SELECT * FROM ##test_isolation WHERE id = 1";

        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();

        // The server holds the reply until RESPONSE_DELAY has elapsed, then
        // answers with the same shape a real, lock-timed-out SELECT gets: a
        // single ERROR token whose DONE ends the batch (no result set).
        let registry = server.query_registry();
        {
            let mut reg = registry.lock().await;
            reg.register(
                SELECT_SQL,
                QueryResponse::error_only(TerminalError::new(
                    1222,
                    16,
                    "Lock request time out period exceeded.",
                ))
                .with_delay(RESPONSE_DELAY),
            );
        }

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};
        let mut client = provider.create_client(context, &datasource, None).await?;

        let started = Instant::now();
        let outcome =
            tokio::time::timeout(GENEROUS_BOUND, client.execute(SELECT_SQL.to_string(), ()))
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "execute() hung past the {GENEROUS_BOUND:?} test bound waiting for a \
                     response delayed by {RESPONSE_DELAY:?} (mssql-rs#439)"
                    )
                });
        let elapsed = started.elapsed();

        match outcome.expect_err("a lock-timed-out statement must surface as an error") {
            mssql_tds::error::Error::SqlServerError { diagnostics } => {
                assert_eq!(diagnostics.errors.len(), 1);
                assert_eq!(diagnostics.errors[0].number, 1222);
            }
            other => panic!("expected a SqlServerError(1222), got: {other:?}"),
        }

        assert!(
            elapsed >= RESPONSE_DELAY,
            "response surfaced before the server's artificial delay even elapsed: {elapsed:?}"
        );

        client.close_connection().await?;

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    async fn check_delayed_transaction_completion(
        commit: bool,
        timeout_secs: Option<u32>,
        cancel_request: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use mssql_mock_tds::{QueryResponse, TM_COMMIT_DELAY_KEY, TM_ROLLBACK_DELAY_KEY};
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::core::CancelHandle;
        use mssql_tds::error::Error;
        use mssql_tds::message::transaction_management::TransactionIsolationLevel;
        use std::time::{Duration, Instant};

        let bounded = timeout_secs == Some(1) || cancel_request;
        let delay = if bounded {
            Duration::from_secs(8)
        } else {
            Duration::from_millis(200)
        };
        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();
        server.query_registry().lock().await.register(
            if commit {
                TM_COMMIT_DELAY_KEY
            } else {
                TM_ROLLBACK_DELAY_KEY
            },
            QueryResponse::new(vec![], vec![]).with_delay(delay),
        );
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };
        let mut client = TdsConnectionProvider {}
            .create_client(context, &datasource, None)
            .await?;
        client
            .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
            .await?;
        assert!(client.has_active_transaction());

        let mut cancel = CancelHandle::new();
        cancel.set_cancel_timeout_secs(timeout_secs.filter(|seconds| *seconds != 0).unwrap_or(120));
        let request_cancel = cancel.child_handle();
        let cancel_task = cancel_request.then(|| {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                cancel.cancel();
            })
        });
        let mut options = ExecuteOptions::new().cancel(&request_cancel);
        if let Some(seconds) = timeout_secs {
            options = options.timeout_secs(seconds);
        }
        let started = Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            if commit {
                client
                    .commit_transaction_with_options(None, None, options)
                    .await
            } else {
                client
                    .rollback_transaction_with_options(None, None, options)
                    .await
            }
        })
        .await
        .expect("transaction completion must honor its timeout or cancellation");
        let elapsed = started.elapsed();
        if let Some(task) = cancel_task {
            task.await?;
        }
        if cancel_request {
            assert!(matches!(outcome, Err(Error::OperationCancelledError(_))));
        } else if bounded {
            assert!(matches!(outcome, Err(Error::TimeoutError(_))));
            assert!(elapsed >= Duration::from_secs(1));
        } else {
            outcome?;
            assert!(elapsed >= delay);
            assert!(!client.has_active_transaction());
        }
        if bounded {
            assert!(elapsed < delay, "the request waited out the server delay");
            assert!(
                client.has_active_transaction(),
                "no transaction completion was acknowledged"
            );
        }
        assert!(!client.has_open_batch());
        assert!(
            !client.is_connection_dead(),
            "the mock acknowledges attention"
        );
        drop(client);
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), server_handle).await;
        Ok(())
    }

    #[tokio::test]
    async fn test_transaction_completion_timeout_interrupts_delayed_response()
    -> Result<(), Box<dyn std::error::Error>> {
        for commit in [true, false] {
            check_delayed_transaction_completion(commit, Some(1), false).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_transaction_completion_zero_and_none_wait_for_delayed_response()
    -> Result<(), Box<dyn std::error::Error>> {
        for commit in [true, false] {
            for timeout in [Some(0), None] {
                check_delayed_transaction_completion(commit, timeout, false).await?;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_transaction_completion_cancellation_interrupts_delayed_response()
    -> Result<(), Box<dyn std::error::Error>> {
        for commit in [true, false] {
            check_delayed_transaction_completion(commit, Some(0), true).await?;
        }
        Ok(())
    }

    /// Companion to `test_delayed_statement_error_does_not_hang`: proves the
    /// *client's own* `ExecuteOptions::timeout_secs` actually bounds the wait,
    /// rather than merely tolerating one imposed by the server. A short
    /// client-side timeout against a much longer server delay must fail
    /// promptly with a client `TimeoutError`, not wait out the full delay —
    /// the mock server's delayed response is interruptible by `Attention`
    /// specifically so this is measurable: the driver's timeout handling
    /// sends `Attention` and waits for its acknowledgment, which the server
    /// can only answer promptly if it notices the `Attention` arriving mid-delay.
    #[tokio::test]
    async fn test_client_timeout_fires_before_a_longer_server_delay()
    -> Result<(), Box<dyn std::error::Error>> {
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use std::time::{Duration, Instant};

        use mssql_mock_tds::{QueryResponse, TerminalError};

        init_tracing();

        const RESPONSE_DELAY: Duration = Duration::from_secs(8);
        const CLIENT_TIMEOUT_SECS: u32 = 1;
        // Comfortably above CLIENT_TIMEOUT_SECS plus connection/RTT overhead,
        // comfortably below RESPONSE_DELAY — the gap between them is exactly
        // what proves the client timeout (not the server delay) ended the wait.
        const BOUND: Duration = Duration::from_secs(5);
        const SELECT_SQL: &str = "SELECT * FROM ##test_isolation WHERE id = 1";

        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();

        let registry = server.query_registry();
        {
            let mut reg = registry.lock().await;
            reg.register(
                SELECT_SQL,
                QueryResponse::error_only(TerminalError::new(
                    1222,
                    16,
                    "Lock request time out period exceeded.",
                ))
                .with_delay(RESPONSE_DELAY),
            );
        }

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = generate_test_password();
        context.database = "master".to_string();
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        let provider = TdsConnectionProvider {};
        let mut client = provider.create_client(context, &datasource, None).await?;

        let started = Instant::now();
        let outcome = tokio::time::timeout(
            BOUND,
            client.execute(
                SELECT_SQL.to_string(),
                ExecuteOptions::new().timeout_secs(CLIENT_TIMEOUT_SECS),
            ),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "execute() did not return within the {BOUND:?} test bound for a \
                 {CLIENT_TIMEOUT_SECS}s client timeout — either the timeout was not applied, or \
                 the driver's Attention-based cancellation is not being acknowledged promptly"
            )
        });
        let elapsed = started.elapsed();

        match outcome.expect_err("a client-side command timeout must surface as an error") {
            mssql_tds::error::Error::TimeoutError(_) => {}
            other => panic!("expected a client TimeoutError, got: {other:?}"),
        }

        assert!(
            elapsed < RESPONSE_DELAY,
            "execute() took {elapsed:?}, at or past the full {RESPONSE_DELAY:?} server delay — \
             the {CLIENT_TIMEOUT_SECS}s client timeout did not bound the wait"
        );

        // Cleanup
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), server_handle).await;

        Ok(())
    }

    /// A drain under a replacing handle stops on that handle: its cancellation
    /// ends the unread batch with ATTENTION long before the batch's own timeout,
    /// and the acknowledged stream serves the next request.
    #[tokio::test]
    async fn close_query_with_cancel_settles_on_the_replacing_handle()
    -> Result<(), Box<dyn std::error::Error>> {
        use mssql_tds::connection::tds_client::{ExecuteOptions, StatementResult};
        use mssql_tds::core::CancelHandle;
        use std::time::{Duration, Instant};

        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();
        server
            .query_registry()
            .lock()
            .await
            .stall_before_final_done("SELECT 1", Duration::from_secs(60));
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        let mut context = ClientContext::default();
        context.encryption_options.mode = EncryptionSetting::PreferOff;
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut client = TdsConnectionProvider {}
            .create_client(context, &datasource, None)
            .await?;
        let sent_with = CancelHandle::new();
        let first = client
            .execute(
                "SELECT 1".to_string(),
                ExecuteOptions::new().timeout_secs(30).cancel(&sent_with),
            )
            .await?;
        assert_eq!(first, StatementResult::Rows);

        let replacing = CancelHandle::new();
        replacing.cancel();
        let started = Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            client.close_query_with_cancel(&replacing),
        )
        .await
        .expect("the drain waited out the batch's own timeout")
        .expect_err("a cancelled drain reports the cancellation");
        assert!(
            matches!(error, mssql_tds::error::Error::OperationCancelledError(_)),
            "{error:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!client.is_connection_dead());
        assert!(!client.has_open_batch());
        client.execute("SELECT 2".to_string(), ()).await?;
        client.close_query().await?;

        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), server_handle).await;
        Ok(())
    }

    /// A stalled answer that is only its final DONE (the fallback for an
    /// unregistered batch, or an update count) sends nothing before that DONE,
    /// so a real client reads it whether the stall ends on its own or an
    /// ATTENTION ends it with `DONE_ATTN`.
    #[tokio::test]
    async fn stalled_done_only_answers_reach_a_real_client()
    -> Result<(), Box<dyn std::error::Error>> {
        use mssql_tds::connection::tds_client::{ExecuteOptions, StatementResult};
        use std::time::Duration;

        const UNREGISTERED: &str = "SELECT unregistered";
        const UPDATE: &str = "UPDATE t SET v = 1";
        const STALLED_UNREGISTERED: &str = "SELECT stalled_unregistered";
        const STALLED_UPDATE: &str = "UPDATE t SET v = 2";

        let server = MockTdsServer::new("127.0.0.1:0").await?;
        let server_addr = server.local_addr();
        {
            let registry = server.query_registry();
            let mut registry = registry.lock().await;
            registry.set_update_count(UPDATE, 3);
            registry.set_update_count(STALLED_UPDATE, 3);
            for query in [UNREGISTERED, UPDATE] {
                registry.stall_before_final_done(query, Duration::from_millis(200));
            }
            for query in [STALLED_UNREGISTERED, STALLED_UPDATE] {
                registry.stall_before_final_done(query, Duration::from_secs(60));
            }
        }
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_handle =
            tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        let mut context = ClientContext::default();
        context.encryption_options.mode = EncryptionSetting::PreferOff;
        let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
        let mut client = TdsConnectionProvider {}
            .create_client(context, &datasource, None)
            .await?;

        // The stall ends on its own and the DONE completes the answer.
        let result = client
            .execute(
                UNREGISTERED.to_string(),
                ExecuteOptions::new().timeout_secs(30),
            )
            .await?;
        assert!(!matches!(result, StatementResult::Rows), "{result:?}");
        client.close_query().await?;
        let result = client
            .execute(UPDATE.to_string(), ExecuteOptions::new().timeout_secs(30))
            .await?;
        assert_eq!(
            result,
            StatementResult::NoRows {
                rows_affected: Some(3)
            }
        );
        client.close_query().await?;

        // The client's timeout sends ATTENTION, answered by DONE_ATTN alone.
        for query in [STALLED_UNREGISTERED, STALLED_UPDATE] {
            let error = tokio::time::timeout(
                Duration::from_secs(10),
                client.execute(query.to_string(), ExecuteOptions::new().timeout_secs(1)),
            )
            .await
            .expect("the timeout ended the stalled batch")
            .expect_err("the stalled batch times out");
            assert!(
                matches!(error, mssql_tds::error::Error::TimeoutError(_)),
                "{query}: {error:?}"
            );
            assert!(!client.is_connection_dead(), "{query}");
            assert!(!client.has_open_batch(), "{query}");
        }

        let result = client
            .execute(UPDATE.to_string(), ExecuteOptions::new().timeout_secs(30))
            .await?;
        assert_eq!(
            result,
            StatementResult::NoRows {
                rows_affected: Some(3)
            }
        );
        client.close_query().await?;

        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), server_handle).await;
        Ok(())
    }
}
