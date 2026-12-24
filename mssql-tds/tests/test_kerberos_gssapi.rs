// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Integration tests for Kerberos/GSSAPI authentication.
//!
//! These tests require a Kerberos environment to be set up.
//! Run from the kerberos-test directory with:
//!   ./setup.sh  # Set up the test environment
//!   cargo test --features gssapi test_kerberos
//!
//! The test environment provides:
//! - Samba AD DC at dc.example.local (KDC)
//! - SQL Server at sql.example.local with Kerberos enabled
//! - Test user: testuser@EXAMPLE.LOCAL / TestUser123!

#![cfg(unix)]

use mssql_tds::security::unix::{GssapiContext, has_valid_credentials, is_gssapi_available};
use mssql_tds::security::{IntegratedAuthConfig, SecurityContext, SecurityPackage};
use std::env;

/// Test that GSSAPI library availability check works correctly.
///
/// The library is loaded via dlopen at runtime, so availability depends on
/// whether libgssapi_krb5.so is installed on the system. This matches ODBC's
/// approach of having no compile-time krb5 dependency.
#[test]
fn test_gssapi_available() {
    let available = is_gssapi_available();

    // On Alpine (musl) without krb5-dev, GSSAPI won't be available - this is expected.
    // On macOS, GSSAPI may not be available in CI environments since Homebrew's krb5
    // is keg-only and requires special library path configuration.
    // On standard Linux systems with krb5 installed, it should be available.
    #[cfg(target_env = "musl")]
    {
        println!(
            "GSSAPI library availability on musl: {}",
            if available {
                "available"
            } else {
                "not available (expected if krb5-dev not installed)"
            }
        );
        // On musl, availability depends on whether krb5 package is installed
    }

    #[cfg(all(target_os = "macos", not(target_env = "musl")))]
    {
        println!(
            "GSSAPI library availability on macOS: {}",
            if available {
                "available"
            } else {
                "not available (expected in CI)"
            }
        );
        // On macOS, we just verify the function doesn't panic - availability is optional
    }

    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    {
        assert!(
            available,
            "GSSAPI library (libgssapi_krb5) should be available on glibc Linux"
        );
    }
}

/// Test GssapiContext creation with valid SPN
///
/// With the dlopen-based approach, this test works on all platforms including musl.
/// If libgssapi_krb5 is not installed, GssapiContext::new() returns an error early.
#[test]
fn test_gssapi_context_creation() {
    let config = IntegratedAuthConfig::new();
    let result = GssapiContext::new(&config, "sql.example.local", 1433);

    // This will fail if GSSAPI is not available or no credentials exist
    match result {
        Ok(ctx) => {
            assert_eq!(ctx.spn(), "MSSQLSvc/sql.example.local:1433");
            assert!(!ctx.is_complete());
        }
        Err(e) => {
            // Expected if GSSAPI library not available or no Kerberos ticket
            println!(
                "GssapiContext creation failed (expected without krb5/ticket): {:?}",
                e
            );
        }
    }
}

/// Test GssapiContext with explicit SPN
#[test]
fn test_gssapi_context_with_explicit_spn() {
    let config = IntegratedAuthConfig::with_spn("MSSQLSvc/custom.host:5000".to_string());
    let result = GssapiContext::new(&config, "server", 1433);

    match result {
        Ok(ctx) => {
            assert_eq!(ctx.spn(), "MSSQLSvc/custom.host:5000");
        }
        Err(_) => {
            // Expected if GSSAPI not available or no Kerberos ticket
        }
    }
}

/// Integration test for full Kerberos authentication flow (token generation only).
///
/// This test requires:
/// 1. A running Kerberos environment (./kerberos-test/setup.sh)
/// 2. A valid Kerberos ticket (kinit testuser@EXAMPLE.LOCAL)
///
/// Set KERBEROS_TEST=1 to enable this test.
#[test]
#[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
fn test_kerberos_token_generation() {
    if env::var("KERBEROS_TEST").is_err() {
        println!("Skipping Kerberos test - set KERBEROS_TEST=1 to enable");
        return;
    }

    // Check for valid credentials
    if !has_valid_credentials() {
        panic!("No valid Kerberos credentials. Run 'kinit testuser@EXAMPLE.LOCAL' first.");
    }

    // Create context
    let config = IntegratedAuthConfig::new().with_package(SecurityPackage::Kerberos);
    let mut ctx = GssapiContext::new(&config, "sql.example.local", 1433)
        .expect("Failed to create GSSAPI context");

    assert_eq!(ctx.spn(), "MSSQLSvc/sql.example.local:1433");
    assert_eq!(ctx.package_name(), "Kerberos");
    assert!(!ctx.is_complete());

    // Generate initial token
    let token = ctx
        .generate_token(None)
        .expect("Failed to generate initial token");

    assert!(!token.data.is_empty(), "Token should not be empty");
    println!("Generated token of {} bytes", token.data.len());

    // The token should be a valid GSSAPI/Kerberos token
    // It typically starts with 0x60 (ASN.1 APPLICATION tag)
    if !token.data.is_empty() {
        println!("Token first byte: 0x{:02x}", token.data[0]);
        // Kerberos tokens wrapped in GSSAPI start with 0x60
        assert!(
            token.data[0] == 0x60,
            "Expected GSSAPI wrapped token starting with 0x60"
        );
    }

    // Check completion status
    println!(
        "Authentication complete: {}, Token complete flag: {}",
        ctx.is_complete(),
        token.is_complete
    );
}

/// Test credential checking
#[test]
fn test_has_valid_credentials() {
    // This just tests that the function doesn't panic.
    // With dlopen, this returns false if GSSAPI library is not available.
    let has_creds = has_valid_credentials();
    println!("Has valid Kerberos credentials: {}", has_creds);
}

/// Requires the port-only SPN fixture from kerberos-test/configure-kerberos.sh.
#[test]
#[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
fn test_kerberos_spn_port_and_explicit_formats() {
    if env::var("KERBEROS_TEST").is_err() {
        println!("Skipping Kerberos test - set KERBEROS_TEST=1 to enable");
        return;
    }

    assert!(has_valid_credentials(), "Run kinit before testing SPNs");
    for (spn, imported) in [
        (None, "MSSQLSvc@sql.example.local:1433"),
        (
            Some("MSSQLSvc/sql.example.local:1433"),
            "MSSQLSvc@sql.example.local:1433",
        ),
        (
            Some("MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL"),
            "MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL",
        ),
        (
            Some("MSSQLSvc@sql.example.local:1433"),
            "MSSQLSvc@sql.example.local:1433",
        ),
    ] {
        let config = match spn {
            Some(spn) => IntegratedAuthConfig::with_spn(spn.to_string()),
            None => IntegratedAuthConfig::new(),
        };
        let mut ctx = GssapiContext::new(&config, "sql.example.local", 1433).unwrap();
        let token = ctx.generate_token(None).unwrap();
        assert_eq!(ctx.imported_name(), imported);
        assert_eq!(token.data.first(), Some(&0x60), "{spn:?}");
        assert_eq!(ctx.negotiation().package.as_deref(), Some("Kerberos"));
    }

    for (config, port) in [
        (IntegratedAuthConfig::new(), 14333),
        (
            IntegratedAuthConfig::with_spn("MSSQLSvc/sql.example.local:14333".to_string()),
            1433,
        ),
        (
            IntegratedAuthConfig::with_spn(
                "MSSQLSvc/sql.example.local:14333@EXAMPLE.LOCAL".to_string(),
            ),
            1433,
        ),
        (
            IntegratedAuthConfig::with_spn("MSSQLSvc/sql.example.local".to_string()),
            1433,
        ),
    ] {
        let mut ctx = GssapiContext::new(&config, "sql.example.local", port).unwrap();
        let error = ctx.generate_token(None).unwrap_err();
        match error {
            mssql_tds::security::SecurityError::GssapiError { minor, .. } => {
                // RFC 4120 section 7.5.9: KDC_ERR_S_PRINCIPAL_UNKNOWN (7),
                // represented by MIT/Heimdal's krb5 error-table base plus 7.
                assert_eq!(minor, 0x96c73a07, "{}", ctx.spn());
            }
            other => panic!("Expected an unknown service principal, got {other}"),
        }
    }
}

// =============================================================================
// Full End-to-End TDS Client Tests with Kerberos Authentication
// =============================================================================

mod e2e {
    use super::*;
    use mssql_tds::connection::client_context::{ClientContext, TdsAuthenticationMethod};
    use mssql_tds::connection::connect_stage;
    use mssql_tds::connection::tds_client::{ResultSet, TdsClient};
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
    use mssql_tds::security::{IntegratedIdentity, SecurityError};

    /// Creates a ClientContext configured for Kerberos/SSPI authentication.
    fn create_kerberos_context() -> ClientContext {
        let mut context = ClientContext::default();

        // Use SSPI authentication (Kerberos on Linux via GSSAPI)
        context.tds_authentication_method = TdsAuthenticationMethod::SSPI;

        // No username/password needed for integrated auth
        context.user_name = String::new();
        context.password = String::new();

        // Database
        context.database = "master".to_string();

        // Increase timeout for Kerberos (GSSAPI can be slower)
        context.connect_timeout = 60;

        // Encryption settings - trust the test server certificate
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::On,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };

        context
    }

    /// Full end-to-end test: Connect to SQL Server using Kerberos and run a query.
    ///
    /// This test:
    /// 1. Creates a TDS client with SSPI/Kerberos authentication
    /// 2. Connects to sql.example.local:1433
    /// 3. Executes a simple query
    /// 4. Verifies the result
    ///
    /// Requirements:
    /// - Kerberos environment running (./kerberos-test/setup.sh)
    /// - Valid Kerberos ticket (kinit testuser@EXAMPLE.LOCAL)
    /// - Set KERBEROS_TEST=1 to run
    #[tokio::test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    async fn test_kerberos_full_connection() {
        if env::var("KERBEROS_TEST").is_err() {
            println!("Skipping Kerberos test - set KERBEROS_TEST=1 to enable");
            return;
        }

        // Check for valid credentials first
        if !has_valid_credentials() {
            panic!("No valid Kerberos credentials. Run 'kinit testuser@EXAMPLE.LOCAL' first.");
        }

        println!("=== Starting Kerberos E2E Connection Test ===");

        // Create context for Kerberos auth
        let context = create_kerberos_context();

        // Connect to SQL Server
        let provider = TdsConnectionProvider {};
        let datasource = "sql.example.local,1433";

        println!(
            "Connecting to {} with Kerberos authentication...",
            datasource
        );

        let mut client: TdsClient = provider
            .create_client(context, datasource, None)
            .await
            .expect("Failed to connect to SQL Server with Kerberos");

        println!("✓ Connected successfully!");

        // Execute a simple query to verify the connection works
        let query = "SELECT SUSER_NAME() AS CurrentUser, DB_NAME() AS CurrentDatabase";
        println!("Executing query: {}", query);

        client
            .execute(query.to_string(), ())
            .await
            .expect("Failed to execute query");

        // Get the result
        if client.on_rows()
            && let Some(row) = client.next_row().await.expect("Failed to get row")
        {
            println!("Query returned a result set");
            let current_user = &row[0];
            let current_db = &row[1];

            println!("✓ Current User: {:?}", current_user);
            println!("✓ Current Database: {:?}", current_db);

            // Verify we're authenticated as the expected user
            // The user should be something like EXAMPLE\testuser
            let user_str = format!("{:?}", current_user);
            assert!(
                user_str.contains("testuser") || user_str.contains("TESTUSER"),
                "Expected to be authenticated as testuser, got: {}",
                user_str
            );
        } else {
            panic!("No result set or rows returned from query");
        }

        // Move to completion
        while client
            .advance_to_rows()
            .await
            .expect("Failed to move to next")
        {}

        println!("=== Kerberos E2E Connection Test PASSED ===");
    }

    /// Test that we can execute multiple queries on a Kerberos-authenticated connection.
    #[tokio::test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    async fn test_kerberos_multiple_queries() {
        if env::var("KERBEROS_TEST").is_err() {
            return;
        }

        if !has_valid_credentials() {
            panic!("No valid Kerberos credentials.");
        }

        let context = create_kerberos_context();
        let provider = TdsConnectionProvider {};

        let mut client: TdsClient = provider
            .create_client(context, "sql.example.local,1433", None)
            .await
            .expect("Failed to connect");

        // Query 1: Get server version
        client
            .execute("SELECT @@VERSION".to_string(), ())
            .await
            .expect("Query 1 failed");
        if client.on_rows()
            && let Some(row) = client.next_row().await.expect("Failed to read row")
        {
            println!("SQL Server Version: {:?}", row[0]);
        }
        while client.advance_to_rows().await.expect("Failed") {}

        // Query 2: Get current time
        client
            .execute("SELECT GETDATE() AS ServerTime".to_string(), ())
            .await
            .expect("Query 2 failed");
        if client.on_rows()
            && let Some(row) = client.next_row().await.expect("Failed to read row")
        {
            println!("Server Time: {:?}", row[0]);
        }
        while client.advance_to_rows().await.expect("Failed") {}

        // Query 3: Get authentication info
        client
            .execute(
                "SELECT auth_scheme FROM sys.dm_exec_connections WHERE session_id = @@SPID"
                    .to_string(),
                (),
            )
            .await
            .expect("Query 3 failed");
        if client.on_rows()
            && let Some(row) = client.next_row().await.expect("Failed to read row")
        {
            let auth_scheme = format!("{:?}", row[0]);
            println!("Authentication Scheme: {}", auth_scheme);
            // Should be KERBEROS for integrated auth
            assert!(
                auth_scheme.contains("KERBEROS") || auth_scheme.contains("NTLM"),
                "Expected KERBEROS or NTLM auth scheme, got: {}",
                auth_scheme
            );
        }
        while client.advance_to_rows().await.expect("Failed") {}

        println!("✓ Multiple queries on Kerberos connection succeeded!");
    }

    /// Test connection with an explicit port-qualified host-based SPN.
    #[tokio::test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    async fn test_kerberos_with_explicit_spn() {
        if env::var("KERBEROS_TEST").is_err() {
            return;
        }

        if !has_valid_credentials() {
            panic!("No valid Kerberos credentials.");
        }

        let mut context = create_kerberos_context();
        context.server_spn = Some("MSSQLSvc@sql.example.local:1433".to_string());

        let provider = TdsConnectionProvider {};

        let mut client: TdsClient = provider
            .create_client(context, "sql.example.local,1433", None)
            .await
            .expect("Failed to connect with explicit SPN");

        // Verify connection works
        client
            .execute("SELECT 1 AS Test".to_string(), ())
            .await
            .expect("Query failed");
        if client.on_rows()
            && let Some(row) = client.next_row().await.expect("Failed")
        {
            println!("Explicit SPN test result: {:?}", row[0]);
        }
        while client.advance_to_rows().await.expect("Failed") {}

        println!("✓ Connection with explicit SPN succeeded!");
    }

    /// Test connection via IP address, which requires reverse DNS lookup for SPN.
    ///
    /// This test verifies that when connecting to a SQL Server by IP address:
    /// 1. The reverse DNS lookup resolves the IP to an FQDN
    /// 2. The SPN is constructed using the resolved FQDN
    /// 3. Kerberos authentication succeeds with the correct SPN
    ///
    /// Requirements:
    /// - Kerberos environment running (./kerberos-test/setup.sh)
    /// - Valid Kerberos ticket (kinit testuser@EXAMPLE.LOCAL)
    /// - Reverse DNS configured: 172.20.0.20 -> sql.example.local
    /// - Set KERBEROS_TEST=1 to run
    #[tokio::test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    async fn test_kerberos_connection_via_ip_address() {
        if env::var("KERBEROS_TEST").is_err() {
            println!("Skipping Kerberos test - set KERBEROS_TEST=1 to enable");
            return;
        }

        if !has_valid_credentials() {
            panic!("No valid Kerberos credentials. Run 'kinit testuser@EXAMPLE.LOCAL' first.");
        }

        println!("=== Starting Kerberos IP Address Connection Test ===");

        // Create context for Kerberos auth
        let context = create_kerberos_context();

        // Connect using IP address instead of hostname
        // The reverse DNS lookup should resolve 172.20.0.20 -> sql.example.local
        // and construct SPN: MSSQLSvc/sql.example.local:1433
        let provider = TdsConnectionProvider {};
        let datasource = "172.20.0.20,1433"; // IP address, not hostname!

        println!(
            "Connecting to {} (IP address) with Kerberos authentication...",
            datasource
        );
        println!("  Expected: Reverse DNS lookup resolves IP to sql.example.local");
        println!("  Expected: SPN constructed as MSSQLSvc/sql.example.local:1433");

        let mut client: TdsClient = provider
            .create_client(context, datasource, None)
            .await
            .expect("Failed to connect to SQL Server via IP address with Kerberos");

        println!("✓ Connected successfully via IP address!");

        // Execute a query to verify the connection and authentication
        let query = "SELECT SUSER_NAME() AS CurrentUser, auth_scheme FROM sys.dm_exec_connections WHERE session_id = @@SPID";
        println!("Executing query: {}", query);

        client
            .execute(query.to_string(), ())
            .await
            .expect("Failed to execute query");

        if client.on_rows()
            && let Some(row) = client.next_row().await.expect("Failed to get row")
        {
            let current_user = format!("{:?}", row[0]);
            let auth_scheme = format!("{:?}", row[1]);

            println!("✓ Current User: {}", current_user);
            println!("✓ Auth Scheme: {}", auth_scheme);

            // Verify we're authenticated as the expected user
            assert!(
                current_user.contains("testuser") || current_user.contains("TESTUSER"),
                "Expected to be authenticated as testuser, got: {}",
                current_user
            );

            // Verify Kerberos was used
            assert!(
                auth_scheme.contains("KERBEROS"),
                "Expected KERBEROS auth scheme when connecting via IP, got: {}",
                auth_scheme
            );
        } else {
            panic!("No result set or rows returned from query");
        }

        while client
            .advance_to_rows()
            .await
            .expect("Failed to move to next")
        {}

        println!("=== Kerberos IP Address Connection Test PASSED ===");
        println!("✓ Reverse DNS lookup correctly resolved IP to FQDN for SPN construction!");
    }

    /// The fields of every `login` connect stage a connection opened.
    #[derive(Clone, Default)]
    struct LoginStages(
        std::sync::Arc<std::sync::Mutex<Vec<std::collections::BTreeMap<&'static str, String>>>>,
    );

    struct Fields<'a>(&'a mut std::collections::BTreeMap<&'static str, String>);

    impl tracing::field::Visit for Fields<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name(), format!("{value:?}"));
        }
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name(), value.to_string());
        }
    }

    impl tracing::Subscriber for LoginStages {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.is_span() && metadata.target() == connect_stage::TARGET
        }
        fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            let mut stages = self.0.lock().unwrap();
            let mut fields = std::collections::BTreeMap::new();
            fields.insert("name", attrs.metadata().name().to_string());
            attrs.record(&mut Fields(&mut fields));
            stages.push(fields);
            tracing::span::Id::from_u64(stages.len() as u64)
        }
        fn record(&self, span: &tracing::span::Id, values: &tracing::span::Record<'_>) {
            let mut stages = self.0.lock().unwrap();
            let index = usize::try_from(span.into_u64()).unwrap() - 1;
            values.record(&mut Fields(&mut stages[index]));
        }
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    impl LoginStages {
        fn login(&self) -> std::collections::BTreeMap<&'static str, String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .rfind(|stage| stage.get("name").map(String::as_str) == Some(connect_stage::LOGIN))
                .cloned()
                .expect("a login stage")
        }
    }

    /// The login stage records the package asked for and the mechanism
    /// GSSAPI used, and the server confirms the scheme.
    #[tokio::test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    async fn test_kerberos_login_records_its_negotiation() {
        if env::var("KERBEROS_TEST").is_err() {
            return;
        }
        assert!(has_valid_credentials(), "No valid Kerberos credentials.");

        let stages = LoginStages::default();
        let _guard = tracing::subscriber::set_default(stages.clone());
        let mut client: TdsClient = TdsConnectionProvider {}
            .create_client(create_kerberos_context(), "sql.example.local,1433", None)
            .await
            .expect("Failed to connect with Kerberos");
        let login = stages.login();
        assert_eq!(
            login.get(connect_stage::PACKAGE).map(String::as_str),
            Some("Kerberos")
        );
        assert_eq!(
            login
                .get(connect_stage::NEGOTIATED_PACKAGE)
                .map(String::as_str),
            Some("Kerberos")
        );
        assert_eq!(
            login
                .get(connect_stage::NEGOTIATION_COMPLETE)
                .map(String::as_str),
            Some("true")
        );

        client
            .execute(
                "SELECT CONVERT(nvarchar(40), CONNECTIONPROPERTY('auth_scheme'))".to_string(),
                (),
            )
            .await
            .expect("Query failed");
        assert!(client.on_rows());
        let row = client
            .next_row()
            .await
            .expect("Failed to get row")
            .expect("a row");
        assert!(format!("{:?}", row[0]).contains("KERBEROS"), "{:?}", row[0]);
        while client.advance_to_rows().await.expect("Failed") {}
    }

    /// An SPN the KDC does not know fails with GSSAPI's major status and the
    /// Kerberos library's own code under it, both kept.
    #[tokio::test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    async fn test_kerberos_unknown_spn_keeps_the_kerberos_code() {
        if env::var("KERBEROS_TEST").is_err() {
            return;
        }
        assert!(has_valid_credentials(), "No valid Kerberos credentials.");

        let mut context = create_kerberos_context();
        context.server_spn = Some("MSSQLSvc@no-such-host.example.local".to_string());
        let provider = TdsConnectionProvider {};
        let error = match provider
            .create_client(context, "sql.example.local,1433", None)
            .await
        {
            Ok(_) => panic!("an SPN the KDC does not know logged in"),
            Err(error) => error,
        };
        // KRB5KDC_ERR_S_PRINCIPAL_UNKNOWN
        let principal_unknown = (-1_765_328_377_i32) as u32;
        match error {
            mssql_tds::error::Error::Security(SecurityError::GssapiError { minor, .. }) => {
                assert_eq!(minor, principal_unknown, "minor 0x{minor:08X}");
            }
            other => panic!("expected a GSSAPI error, got {other:?}"),
        }
    }

    /// The built-in context bound to one identity's credentials, as a pooled
    /// integrated login is.
    struct BoundToIdentity(IntegratedIdentity);

    impl mssql_tds::security::SecurityContextProvider for BoundToIdentity {
        fn create_context(
            &self,
            config: &IntegratedAuthConfig,
            server: &str,
            port: u16,
        ) -> Result<Box<dyn SecurityContext>, SecurityError> {
            mssql_tds::security::create_bound_security_context(config, &self.0, server, port)
        }
    }

    async fn bound_login(
        identity: &IntegratedIdentity,
    ) -> Result<TdsClient, mssql_tds::error::Error> {
        let mut context = create_kerberos_context();
        context.security_context_provider =
            Some(std::sync::Arc::new(BoundToIdentity(identity.clone())));
        TdsConnectionProvider {}
            .create_client(context, "sql.example.local,1433", None)
            .await
    }

    async fn login_name(client: &mut TdsClient) -> String {
        client
            .execute("SELECT SUSER_NAME()".to_string(), ())
            .await
            .expect("Failed to execute query");
        assert!(client.on_rows());
        let row = client
            .next_row()
            .await
            .expect("Failed to get row")
            .expect("a row");
        let name = format!("{:?}", row[0]).to_ascii_lowercase();
        while client.advance_to_rows().await.expect("Failed") {}
        name
    }

    /// The identity a pool keys integrated logins by is the ticket's principal,
    /// and a login bound to it authenticates as that principal.
    #[tokio::test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    async fn test_kerberos_bound_login_authenticates_as_the_identity_principal() {
        if env::var("KERBEROS_TEST").is_err() {
            return;
        }
        let identity =
            mssql_tds::security::current_integrated_identity().expect("the ticket's principal");
        assert_eq!(
            identity.principal().to_ascii_lowercase(),
            "testuser@example.local"
        );
        let mut client = bound_login(&identity)
            .await
            .expect("a login bound to the ticket's principal");
        assert!(login_name(&mut client).await.contains("testuser"));
    }

    /// A login bound to a principal the credential cache has no ticket for
    /// fails rather than authenticating as the cache's default principal.
    #[tokio::test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    async fn test_kerberos_bound_login_without_that_principals_ticket_fails() {
        if env::var("KERBEROS_TEST").is_err() {
            return;
        }
        assert!(has_valid_credentials(), "No valid Kerberos credentials.");
        let cache = mssql_tds::security::current_integrated_identity()
            .expect("the ticket's identity")
            .credential_cache()
            .to_string();
        let absent = IntegratedIdentity::new("nosuchuser@EXAMPLE.LOCAL".to_string())
            .with_credential_cache(cache.clone());
        match bound_login(&absent).await {
            Ok(_) => panic!("a principal without a ticket logged in"),
            Err(error) => {
                let rendered = format!("{error:?}");
                assert!(rendered.contains("required principal"), "{rendered}");
                assert!(!rendered.contains("nosuchuser"), "{rendered}");
                assert!(!rendered.contains(&cache), "{rendered}");
            }
        }
    }

    /// After the default cache changes to another principal's, that principal is
    /// a different identity, and a login bound to either identity still uses its
    /// own cache's ticket.
    #[test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    fn test_kerberos_bound_login_ignores_a_changed_default_cache() {
        if env::var("KERBEROS_TEST").is_err() {
            return;
        }
        let Some(second_cache) = own_process_variable("KERBEROS_SECOND_CCACHE") else {
            return;
        };
        let first = mssql_tds::security::current_integrated_identity().expect("first identity");
        // SAFETY: nextest runs this test alone in its process, and no other
        // thread has started yet.
        unsafe { env::set_var("KRB5CCNAME", second_cache) };
        let second = mssql_tds::security::current_integrated_identity().expect("second identity");
        assert_ne!(first, second);

        on_runtime(async {
            for (identity, login) in [(&first, "testuser"), (&second, "pooluser")] {
                let mut client = bound_login(identity).await.expect("its own ticket");
                assert!(login_name(&mut client).await.contains(login));
            }
        });

        // `kinit` as someone else replaced the principal in the second cache.
        let replaced = IntegratedIdentity::new(first.principal().to_string())
            .with_credential_cache(second.credential_cache().to_string());
        on_runtime(async {
            match bound_login(&replaced).await {
                Ok(_) => panic!("a cache holding another principal's ticket must not log in"),
                Err(error) => {
                    let rendered = format!("{error:?}");
                    let cache = replaced.credential_cache();
                    let file = cache.rsplit(':').next().unwrap_or(cache);
                    assert!(!rendered.contains(file), "{rendered}");
                }
            }
        });
    }

    /// One principal's tickets in two caches of a collection are two
    /// identities: `KRB5CCNAME` stays the same while the primary cache changes.
    #[test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    fn test_kerberos_identity_names_the_primary_cache_of_a_collection() {
        if env::var("KERBEROS_TEST").is_err() {
            return;
        }
        let Some(collection) = own_process_variable("KERBEROS_COLLECTION") else {
            return;
        };
        let directory = collection
            .strip_prefix("DIR:")
            .expect("a DIR: collection")
            .to_string();
        // SAFETY: as above, no other thread has started yet.
        unsafe { env::set_var("KRB5CCNAME", &collection) };
        let primary = |cache: &str| {
            let cache = format!("DIR::{directory}/{cache}");
            let switched = std::process::Command::new("kswitch")
                .args(["-c", &cache])
                .status()
                .expect("kswitch");
            assert!(switched.success());
            let identity =
                mssql_tds::security::current_integrated_identity().expect("the primary's identity");
            assert_eq!(identity.credential_cache(), cache);
            identity
        };
        let first = primary("tkt1");
        let second = primary("tkt2");
        assert_eq!(first.principal(), second.principal());
        assert_ne!(first, second);
        assert_eq!(primary("tkt1"), first);

        // Bound to the cache that is no longer primary.
        on_runtime(async {
            let mut client = bound_login(&second).await.expect("the keyed cache");
            assert!(login_name(&mut client).await.contains("testuser"));
        });
    }

    /// The variable, for a test that changes `KRB5CCNAME` and so needs
    /// nextest's process per test. Without either the test skips its body,
    /// unless `KERBEROS_REQUIRE_FIXTURES` is set, as run-kerberos-tests.sh does
    /// in CI: then it fails.
    fn own_process_variable(name: &str) -> Option<String> {
        let value = env::var(name).ok().filter(|value| !value.is_empty());
        if env::var("NEXTEST").is_ok() && value.is_some() {
            return value;
        }
        let required = env::var("KERBEROS_REQUIRE_FIXTURES").is_ok_and(|value| !value.is_empty());
        assert!(!required, "run with nextest and set {name}");
        println!("Skipping - run with nextest and set {name}");
        None
    }

    fn on_runtime(future: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future);
    }
}
