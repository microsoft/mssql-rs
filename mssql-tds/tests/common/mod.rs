// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(test)]
use std::default::Default;
use std::env;
use std::sync::Once;

use dotenv::dotenv;
use mssql_tds::connection::client_context::VectorVersion;
use mssql_tds::connection::tds_client::{ResultSet, StatementResult, TdsClient};
use mssql_tds::core::{EncryptionOptions, TdsResult};
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::query::metadata::ColumnMetadata;
use mssql_tds::{
    connection::client_context::ClientContext,
    connection_provider::tds_connection_provider::TdsConnectionProvider, core::EncryptionSetting,
};
use tracing::Level;
use tracing_subscriber::FmtSubscriber;
// This module will have a lot of allow(dead_code). This is because some of the capabilities are being used only in
// some tests. Each test leads to a new binary being created. So if a test is not using parts of Common module, the functions in common
// will end up being analyzed as dead code. So we will allow dead code in this module.

#[allow(dead_code)]
static INIT: Once = Once::new();

/// Capabilities a reduced SQL engine, such as the `azure-sql-db-server` container
/// used for Linux ARM, can lack. `DB_CAPABILITIES` lists the missing ones and is
/// set only by the capability probe, so full SQL Server jobs never skip.
/// Keep in sync with `.pipeline/scripts/probe-sql-capabilities.sh`.
const KNOWN_CAPABILITIES: &[&str] = &[
    "use_database",
    "cross_database_reference",
    "alter_database",
    "create_schema",
    "login_system_db",
    "system_dbs_listed",
    "alias_type_names",
    "utf8_binary_fetch",
];

/// Returns true, after recording the skip, when the server declared `capability`
/// missing; the caller returns early. Unknown names panic so a typo cannot
/// silently skip or run a test. Call from the test body: the skip is attributed
/// to the current thread's name, which libtest sets to the test path.
///
/// Skips are appended to `DB_CAPABILITY_SKIP_LOG` when set; the pipeline checks
/// them against `.pipeline/arm-capability-skips.txt`.
#[allow(dead_code)]
pub fn capability_missing(capability: &str) -> bool {
    assert!(
        KNOWN_CAPABILITIES.contains(&capability),
        "unknown capability {capability:?}"
    );
    let declared = env::var("DB_CAPABILITIES").unwrap_or_default();
    let mut missing = false;
    for name in declared.split([',', ' ']).filter(|name| !name.is_empty()) {
        assert!(
            KNOWN_CAPABILITIES.contains(&name),
            "DB_CAPABILITIES names unknown capability {name:?}"
        );
        missing |= name == capability;
    }
    if !missing {
        return false;
    }

    let exe = std::env::current_exe().ok();
    let binary = exe
        .as_deref()
        .and_then(|path| path.file_stem())
        .and_then(|stem| stem.to_str())
        .map(|stem| match stem.rsplit_once('-') {
            Some((name, hash)) if hash.len() == 16 => name,
            _ => stem,
        })
        .unwrap_or("unknown");
    let thread = std::thread::current();
    let entry = format!(
        "{capability} {}::{binary}::{}",
        env!("CARGO_PKG_NAME"),
        thread.name().unwrap_or("unknown")
    );
    eprintln!("Skipping: server lacks capability: {entry}");
    if let Ok(path) = env::var("DB_CAPABILITY_SKIP_LOG") {
        use std::io::Write;
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("open DB_CAPABILITY_SKIP_LOG");
        writeln!(log, "{entry}").expect("record capability skip");
    }
    true
}

#[allow(dead_code)]
pub fn init_tracing() {
    dotenv().ok();
    let enable_trace = env::var("ENABLE_TEST_TRACE")
        .unwrap_or_else(|_| "false".to_string())
        .parse::<bool>()
        .unwrap();
    if enable_trace {
        INIT.call_once(|| {
            // Initialize the global tracing subscriber for standalone Rust tests
            let subscriber = FmtSubscriber::builder()
                .with_max_level(Level::TRACE)
                .finish();
            tracing::subscriber::set_global_default(subscriber)
                .expect("Setting default subscriber failed");
        });
    }
}

#[allow(dead_code)]
pub(crate) enum ExpectedQueryResultType {
    Update(u64),
    Result(u64),
}

pub fn create_context() -> ClientContext {
    dotenv().ok();
    let mut context = ClientContext::default();
    context.user_name = env::var("DB_USERNAME").expect("DB_USERNAME environment variable not set");
    context.password = env::var("SQL_PASSWORD")
        .or_else(|_| {
            std::fs::read_to_string("/tmp/password")
                .map(|s| s.trim().to_string())
                .map_err(|_| std::env::VarError::NotPresent)
        })
        .expect("SQL_PASSWORD environment variable not set and /tmp/password could not be read");
    context.database = "master".to_string();
    context.encryption_options = EncryptionOptions {
        mode: EncryptionSetting::On,
        trust_server_certificate: trust_server_certificate(),
        host_name_in_cert: env::var("CERT_HOST_NAME").ok(),
        server_certificate: None,
    };
    context
}

/// Build datasource string for TCP connection from environment
#[allow(dead_code)]
pub fn build_tcp_datasource() -> String {
    dotenv().ok();
    let host = env::var("DB_HOST").expect("DB_HOST environment variable not set");
    let port = env::var("DB_PORT")
        .ok()
        .map(|v| v.parse::<u16>().expect("DB_PORT must be a valid u16"))
        .unwrap_or(1433);

    // Always use explicit TCP protocol prefix to avoid Named Pipes fallback
    format!("tcp:{},{}", host, port)
}

/// Build datasource string for TCP connection with explicit protocol prefix
#[allow(dead_code)]
pub fn build_tcp_datasource_explicit() -> String {
    dotenv().ok();
    let host = env::var("DB_HOST").expect("DB_HOST environment variable not set");
    let port = env::var("DB_PORT")
        .ok()
        .map(|v| v.parse::<u16>().expect("DB_PORT must be a valid u16"))
        .unwrap_or(1433);

    format!("tcp:{},{}", host, port)
}

/// Build datasource string for Named Pipe connection
#[allow(dead_code)]
#[cfg(windows)]
pub fn build_named_pipe_datasource() -> String {
    dotenv().ok();
    let host = env::var("DB_HOST").expect("DB_HOST environment variable not set");
    let instance = env::var("DB_INSTANCE").ok();

    if let Some(inst) = instance {
        if inst.is_empty() || inst.eq_ignore_ascii_case("MSSQLSERVER") {
            format!(r"np:\\{}\pipe\sql\query", host)
        } else {
            format!(r"np:\\{}\pipe\MSSQL${}\sql\query", host, inst)
        }
    } else {
        format!(r"np:\\{}\pipe\sql\query", host)
    }
}

/// Build datasource string for Shared Memory connection
#[allow(dead_code)]
#[cfg(windows)]
pub fn build_shared_memory_datasource() -> String {
    dotenv().ok();
    let instance = env::var("DB_INSTANCE").unwrap_or_else(|_| String::new());

    // Normalize MSSQLSERVER to empty string (default instance)
    if instance.is_empty() || instance.eq_ignore_ascii_case("MSSQLSERVER") {
        "lpc:.".to_string()
    } else {
        format!("lpc:{}", instance)
    }
}

#[allow(dead_code)]
pub async fn create_client(datasource: &str) -> TdsResult<TdsClient> {
    let context = create_context();
    let provider = TdsConnectionProvider {};
    let client = provider.create_client(context, datasource, None).await?;
    Ok(client)
}

#[allow(dead_code)]
pub async fn begin_connection(datasource: &str) -> TdsClient {
    create_client(datasource).await.unwrap()
}

/// Opt in explicitly; connection, configuration, and query failures must not become skips.
#[allow(dead_code)]
pub async fn begin_vector16_connection(version: Option<VectorVersion>) -> Option<TdsClient> {
    dotenv().ok();
    if env::var("VECTOR16_TEST").as_deref() != Ok("1") {
        eprintln!(
            "Skipping float16 integration test: set VECTOR16_TEST=1 and DB_DATABASE, \
             and point DB_HOST/DB_PORT at a server with float16 support preprovisioned"
        );
        return None;
    }

    let database = env::var("DB_DATABASE").expect(
        "VECTOR16_TEST=1 requires an explicit DB_DATABASE; no fallback database is allowed",
    );
    assert!(
        !database.trim().is_empty(),
        "VECTOR16_TEST=1 requires a nonempty DB_DATABASE"
    );
    let mut context = create_context();
    context.database = database.clone();
    if let Some(version) = version {
        context.vector_version = version;
    }
    let mut client = TdsConnectionProvider {}
        .create_client(context, &build_tcp_datasource(), None)
        .await
        .expect("VECTOR16_TEST=1 requires a working connection to the configured database");
    let instance_check = env::var("VECTOR16_EXPECTED_INSTANCE")
        .map(|instance| {
            format!(
                " AND CONVERT(nvarchar(128), SERVERPROPERTY('InstanceName')) = N'{}'",
                instance.replace('\'', "''")
            )
        })
        .unwrap_or_default();
    client
        .execute(
            format!(
                "SELECT CASE WHEN DB_NAME() = N'{}'{instance_check} THEN 1 ELSE 0 END",
                database.replace('\'', "''")
            ),
            (),
        )
        .await
        .expect("Failed to verify the configured test database");
    assert_eq!(
        get_scalar_value(&mut client).await.unwrap(),
        Some(ColumnValues::Int(1)),
        "Float16 integration tests must connect to the configured database and expected instance"
    );
    Some(client)
}

pub async fn validate_results(
    client: &mut TdsClient,
    first: StatementResult,
    expected_results: &[ExpectedQueryResultType],
) -> TdsResult<()> {
    // Statement-wise validation. `first` is the `StatementResult` returned by the
    // `execute*` call that produced this batch; later statements are reached with
    // `advance()`. Pure no-op statements (DDL, `SET`, `ROLLBACK`, ...) are
    // collapsed by the client and never surface as a boundary, so they are
    // represented in `expected_results` as `Update(0)` and consume no boundary.
    let mut current = first;

    for (i, expected) in expected_results.iter().enumerate() {
        match expected {
            // Collapsed no-op statement — no surfaced boundary to consume.
            ExpectedQueryResultType::Update(0) => {}
            ExpectedQueryResultType::Update(expected_row_count) => match current {
                StatementResult::NoRows { rows_affected } => {
                    assert_eq!(
                        rows_affected,
                        Some(*expected_row_count),
                        "rows-affected mismatch for update at index {i}"
                    );
                    current = client.advance().await?;
                }
                other => {
                    panic!("expected Update({expected_row_count}) at index {i}, got {other:?}")
                }
            },
            ExpectedQueryResultType::Result(expected_row_count) => match current {
                StatementResult::Rows => {
                    let mut actual_rows: u64 = 0;
                    while client.next_row().await?.is_some() {
                        actual_rows += 1;
                    }
                    assert_eq!(
                        actual_rows, *expected_row_count,
                        "row-count mismatch for result at index {i}"
                    );
                    current = client.advance().await?;
                }
                other => {
                    panic!("expected Result({expected_row_count}) at index {i}, got {other:?}")
                }
            },
        }
    }

    assert!(
        matches!(current, StatementResult::End),
        "more results were produced than expected: {current:?}"
    );

    client.close_query().await?;
    Ok(())
}

pub async fn run_query_and_check_results(
    client: &mut TdsClient,
    query: String,
    expected_results: &[ExpectedQueryResultType],
) {
    let first = client.execute(query, ()).await.unwrap();
    validate_results(client, first, expected_results)
        .await
        .unwrap();
}

#[allow(dead_code)]
pub async fn connect_query_and_validate(
    query: String,
    expected_results: &[ExpectedQueryResultType],
) {
    let mut client = create_client(&build_tcp_datasource()).await.unwrap();
    run_query_and_check_results(&mut client, query, expected_results).await;
}

// Returns the first column of the first row of the result set, and drains the resultset.
#[allow(dead_code)]
pub async fn get_scalar_value(client: &mut TdsClient) -> TdsResult<Option<ColumnValues>> {
    let mut result = None;

    let mut has_rows = client.on_rows();
    if !has_rows {
        has_rows = client.advance_to_rows().await?;
    }
    while has_rows {
        if let Some(row) = client.next_row().await?
            && !row.is_empty()
        {
            result = Some(row[0].clone());
            break;
        }

        has_rows = client.advance_to_rows().await?;
    }

    client.close_query().await?;
    Ok(result)
}

// Returns the first row of the result set, and drains the resultset.
#[allow(dead_code)]
pub async fn get_first_row(
    client: &mut TdsClient,
) -> TdsResult<(Vec<ColumnMetadata>, Vec<ColumnValues>)> {
    let mut result: Vec<ColumnValues> = Vec::new();
    let mut metadata: Vec<ColumnMetadata> = Vec::new();

    let mut has_rows = client.on_rows();
    if !has_rows {
        has_rows = client.advance_to_rows().await?;
    }
    while has_rows {
        if metadata.is_empty() {
            metadata = client.get_metadata().clone();
        }

        if let Some(row) = client.next_row().await? {
            result = row;
            break;
        }

        has_rows = client.advance_to_rows().await?;
    }

    client.close_query().await?;
    Ok((metadata, result))
}

pub fn trust_server_certificate() -> bool {
    env::var("TRUST_SERVER_CERTIFICATE")
        .map(|v| v.parse().unwrap_or(false))
        .unwrap_or(false)
}

// Helper functions for creating different transport contexts

/// Create context and datasource for Named Pipe connection
#[allow(dead_code)]
#[cfg(windows)]
pub fn create_named_pipe_context_and_datasource() -> (ClientContext, String) {
    let context = create_context();
    let datasource = build_named_pipe_datasource();
    (context, datasource)
}

/// Create context and datasource for Shared Memory connection
#[allow(dead_code)]
#[cfg(windows)]
pub fn create_shared_memory_context_and_datasource() -> (ClientContext, String) {
    let context = create_context();
    let datasource = build_shared_memory_datasource();
    (context, datasource)
}
