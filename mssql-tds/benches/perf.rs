// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! TDS client performance benchmarks.
//!
//! Targets:
//! - `connect_only`            — connect + immediate disconnect; isolates the
//!   TLS handshake / login cost (no query).
//! - `fetch_large_encrypted`   — single long-lived connection fetching a large
//!   (~160 MB by default) payload; isolates the encrypt/decrypt + row-parse
//!   path with handshake cost excluded.
//! - `iter_rows`               — many small mixed-type rows over a fresh
//!   connection each iteration.
//! - `connect_fetch_multiple_packets` — connect + multi-result-set fetch.
//!
//! Environment knobs:
//! - `DB_HOST`, `DB_PORT`, `DB_USERNAME`, `SQL_PASSWORD` — connection target.
//! - `TRUST_SERVER_CERTIFICATE` (`true`/`false`), `CERT_HOST_NAME` — TLS validation.
//! - `BENCH_ENCRYPT` (`strict`|`on`|`off`, default `on`) — encryption setting.
//! - `BENCH_MARS` (`off`|`on`, default `off`) — requested and verified on each connection.
//! - `BENCH_SECS` (default `30`) — Criterion measurement time, seconds.
//! - `BENCH_SAMPLES` (default `10`) — Criterion sample size.
//! - `BENCH_FETCH_ROWS` (default `20000`) — rows for `fetch_large_encrypted`
//!   (each row ≈ 8 KB, so total bytes ≈ rows × 8 KB).

use std::env;

#[path = "../../mssql-tds-bench/src/mode.rs"]
mod mode;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use mssql_tds::{
    connection::{
        client_context::ClientContext,
        tds_client::{ResultSet, TdsClient},
    },
    connection_provider::tds_connection_provider::TdsConnectionProvider,
    core::{EncryptionOptions, EncryptionSetting},
};

// mssql-tds-bench also builds this file, as `tds_perf` with its `mars-workloads`
// feature, where native-perf's full runs record SQL Server's and the client's
// CPU for `fetch_large_encrypted` (mssql-tds-bench/perf-lab/mars-gate-policy.md).
// mssql-tds's own `perf` bench does not depend on mssql-tds-bench.
#[cfg(feature = "mars-workloads")]
use mssql_tds_bench::server_cpu::record_server_cpu;

#[cfg(not(feature = "mars-workloads"))]
fn record_server_cpu<T>(
    _: &tokio::runtime::Runtime,
    _: &str,
    _: impl FnMut() -> T,
    _: impl FnMut(T),
) {
}

static QUERY_TO_BENCHMARK: &str = "SELECT * FROM sys.databases; select * from sys.columns";

const ROW_COUNT: u64 = 10_000;

/// Cross-join sys.columns to produce ROW_COUNT rows with 20 columns (mixed types).
fn iter_rows_query() -> String {
    format!(
        r#"SELECT TOP ({ROW_COUNT})
    c1.object_id, c1.name, c1.column_id, c1.system_type_id,
    c1.user_type_id, c1.max_length, c1.precision, c1.scale,
    c1.collation_name, c1.is_nullable, c1.is_ansi_padded, c1.is_rowguidcol,
    c1.is_identity, c1.is_computed, c1.is_filestream, c1.is_replicated,
    c1.is_non_sql_subscribed, c1.is_merge_published, c1.is_dts_replicated, c1.is_xml_document
FROM sys.columns c1
CROSS JOIN sys.columns c2
ORDER BY c1.object_id, c1.column_id"#
    )
}

fn fetch_large_encrypted(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();

    let fetch_rows: u64 = env::var("BENCH_FETCH_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000);
    assert!(fetch_rows > 0, "BENCH_FETCH_ROWS must be positive");
    // Each row carries an ~8 KB payload, so total bytes through the decrypt
    // path ≈ fetch_rows * 8 KB. Default ≈ 160 MB.
    let payload_len: u64 = 8000;
    let query = format!(
        "SELECT TOP ({fetch_rows}) REPLICATE(CAST('X' AS VARCHAR(MAX)), {payload_len}) AS payload \
         FROM sys.all_columns a CROSS JOIN sys.all_columns b"
    );

    // Connect ONCE, outside the timing loop, so we measure only the encrypted
    // fetch + decrypt path, not handshake/login.
    let mut client = match try_connect(&rt) {
        Some(c) => c,
        None => {
            eprintln!(
                "fetch_large_encrypted: skipped — DB unreachable or connection env not set \
                 (expected when running benches without a server)"
            );
            return;
        }
    };

    let mut fetch = || {
        rt.block_on(async {
            client.execute(query.clone(), ()).await.unwrap();
            let mut row_count = 0u64;
            loop {
                while client.next_row().await.unwrap().is_some() {
                    row_count += 1;
                }
                if !client.advance_to_rows().await.unwrap() {
                    break;
                }
            }
            assert_eq!(row_count, fetch_rows);
        });
    };
    let mut group = c.benchmark_group("fetch_large_encrypted");
    group.throughput(Throughput::Bytes(fetch_rows * payload_len));
    let mut measured = false;
    group.bench_function("fetch_large_encrypted", |b| {
        measured = true;
        b.iter(&mut fetch);
    });
    group.finish();
    if measured {
        record_server_cpu(
            &rt,
            "fetch_large_encrypted/fetch_large_encrypted",
            || (),
            |()| fetch(),
        );
    }
}

fn connect_only(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();

    // Criterion runs each benchmark's closure once when the binary is invoked
    // as a test (e.g. `nextest` in CI, where no DB is reachable). Probe first
    // and skip gracefully instead of panicking inside the timing loop.
    if try_connect(&rt).is_none() {
        eprintln!(
            "connect_only: skipped — DB unreachable or connection env not set \
             (expected when running benches without a server)"
        );
        return;
    }

    c.bench_function("connect_only", |b| {
        b.iter(|| {
            rt.block_on(async { drop(connect().await) });
        })
    });
}

fn iter_rows(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();

    let mut group = c.benchmark_group("row_iteration");
    group.throughput(Throughput::Elements(ROW_COUNT));
    group.bench_function("iter_rows", |b| {
        b.iter(|| {
            rt.block_on(async {
                let mut client = connect().await;

                client.execute(iter_rows_query(), ()).await.unwrap();

                let mut row_count = 0u64;
                loop {
                    while client.next_row().await.unwrap().is_some() {
                        row_count += 1;
                    }
                    if !client.advance_to_rows().await.unwrap() {
                        break;
                    }
                }
                assert_eq!(row_count, ROW_COUNT);
            });
        })
    });
    group.finish();
}

fn connect_fetch_multiple_packets(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    c.bench_function("connect_fetch_multiple_packets", |b| {
        b.iter(|| {
            rt.block_on(async {
                let mut client = connect().await;

                let mut sets = 0;
                client
                    .execute(QUERY_TO_BENCHMARK.to_string(), ())
                    .await
                    .unwrap();
                loop {
                    let mut row_count = 0;
                    while client.next_row().await.unwrap().is_some() {
                        row_count += 1;
                    }
                    assert!(row_count > 0);
                    sets += 1;
                    if !client.advance_to_rows().await.unwrap() {
                        break;
                    }
                }
                assert_eq!(sets, 2);
            });
        })
    });
}

async fn connect() -> TdsClient {
    let context = create_context();
    let host = env::var("DB_HOST").expect("DB_HOST environment variable not set");
    let port: u16 = env::var("DB_PORT")
        .expect("DB_PORT not set")
        .parse()
        .expect("invalid DB_PORT");
    let client = TdsConnectionProvider {}
        .create_client(context, &format!("tcp:{host},{port}"), None)
        .await
        .expect("failed to connect to SQL Server");
    assert_eq!(
        client.is_mars_enabled(),
        mode::mars_enabled(),
        "MARS negotiation mismatch"
    );
    client
}

fn try_connect(rt: &tokio::runtime::Runtime) -> Option<TdsClient> {
    dotenv::dotenv().ok();
    if !mode::require_server() && env::var_os("DB_HOST").is_none() {
        return None;
    }
    Some(rt.block_on(connect()))
}

pub fn create_context() -> ClientContext {
    dotenv::dotenv().ok();
    let mut context = ClientContext::default();
    context.mars_enabled = mode::mars_enabled();
    context.user_name = env::var("DB_USERNAME").expect("DB_USERNAME environment variable not set");
    context.password = env::var("SQL_PASSWORD")
        .or_else(|_| {
            std::fs::read_to_string("/tmp/password")
                .map(|s| s.trim().to_string())
                .map_err(|_| std::env::VarError::NotPresent)
        })
        .expect("SQL_PASSWORD environment variable not set and /tmp/password could not be read");
    context.encryption_options = EncryptionOptions {
        mode: env::var("BENCH_ENCRYPT")
            .ok()
            .and_then(|v| match v.to_ascii_lowercase().as_str() {
                "strict" => Some(EncryptionSetting::Strict),
                "on" => Some(EncryptionSetting::On),
                "off" => Some(EncryptionSetting::PreferOff),
                _ => None,
            })
            .unwrap_or(EncryptionSetting::On),
        trust_server_certificate: env::var("TRUST_SERVER_CERTIFICATE")
            .map(|v| v.parse().unwrap_or(false))
            .unwrap_or(false),
        host_name_in_cert: env::var("CERT_HOST_NAME").ok(),
        server_certificate: None,
    };
    context
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .measurement_time(std::time::Duration::from_secs(
            std::env::var("BENCH_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
        ))
        .sample_size(
            std::env::var("BENCH_SAMPLES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10),
        );
    targets = fetch_large_encrypted, connect_only, iter_rows, connect_fetch_multiple_packets
}
criterion_main!(benches);
