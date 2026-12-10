// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! SQL Server's own CPU while a workload runs, which the MARS ON/OFF gate's
//! allowances are derived from (`perf-lab/mars-gate-policy.md`). The counters
//! and query are the ODBC harness's (`kServerCpuQuery` in
//! `mssql-odbc-bench/src/odbc_bench.cpp`), so both gates measure the same CPU.

use std::env;
use std::time::{Duration, Instant};

use mssql_tds::connection::tds_client::{ResultSet, TdsClient};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::datatypes::column_values::ColumnValues;
use serde_json::json;
use tokio::runtime::Runtime;

use crate::{bench_env, create_context};

const QUERY: &str = "SELECT (SELECT CAST(COALESCE(SUM(CAST(total_cpu_usage_ms AS bigint)), 0) AS bigint) \
                     FROM sys.dm_os_schedulers WHERE status = N'VISIBLE ONLINE'), \
                     CAST(process_user_time_ms + process_kernel_time_ms AS bigint) FROM sys.dm_os_sys_info";
/// The process counter advances in 15.6 ms clock ticks on Windows.
const MIN_DURATION: Duration = Duration::from_secs(2);
const MIN_ITERATIONS: u64 = 3;

/// Whole milliseconds of CPU since SQL Server started, 0 where it reports none
/// (Express and LocalDB report no scheduler CPU).
#[derive(Clone, Copy, Debug)]
pub struct Counters {
    /// Its schedulers' workers' (`sys.dm_os_schedulers`): statement execution.
    pub workers_ms: i64,
    /// Every thread's of its process, user and kernel (`sys.dm_os_sys_info`),
    /// which includes the socket I/O the schedulers do not count.
    pub process_ms: i64,
}

/// Reads SQL Server's CPU counters on `client`'s connection.
pub async fn counters(client: &mut TdsClient) -> Result<Counters, String> {
    client
        .execute(QUERY.to_owned(), ())
        .await
        .map_err(|e| e.to_string())?;
    let row = client.next_row().await.map_err(|e| e.to_string())?;
    client.close_query().await.map_err(|e| e.to_string())?;
    match row.as_deref() {
        Some(
            &[
                ColumnValues::BigInt(workers_ms),
                ColumnValues::BigInt(process_ms),
            ],
        ) => Ok(Counters {
            workers_ms,
            process_ms,
        }),
        other => Err(format!("unexpected CPU counters {other:?}")),
    }
}

/// Only `native-perf pairs full` asks for SQL Server's CPU.
fn requested() -> bool {
    env::args_os().any(|arg| arg == "--bench") && env::var("BENCH_SERVER_CPU").as_deref() == Ok("1")
}

/// Runs `routine` on a fresh `setup()` input until it has run at least
/// `MIN_ITERATIONS` times and for `MIN_DURATION`, and records by `id`, in
/// `server-cpu-mars_<off|on>.json`, those iterations, their own wall time and
/// the CPU each of SQL Server's counters advanced meanwhile. A monitor
/// connection with MARS off reads the counters before and after, so it shares
/// none of the measured connection's MARS machinery.
///
/// Call it only for a benchmark Criterion measured, as for
/// [`record_allocations`](crate::alloc::record_allocations). A counter SQL
/// Server does not report is left out, and `native-perf` reports its share as
/// not measured.
pub fn record_server_cpu<T>(
    rt: &Runtime,
    id: &str,
    mut setup: impl FnMut() -> T,
    mut routine: impl FnMut(T),
) {
    if !requested() {
        return;
    }
    let mut monitor = match rt.block_on(connect_monitor()) {
        Ok(monitor) => monitor,
        Err(error) => {
            eprintln!("{id}: SQL Server CPU not measured: {error}");
            return;
        }
    };
    let before = rt.block_on(counters(&mut monitor));
    let (mut iterations, mut wall) = (0u64, Duration::ZERO);
    while iterations < MIN_ITERATIONS || wall < MIN_DURATION {
        let input = setup();
        let start = Instant::now();
        routine(input);
        wall += start.elapsed();
        iterations += 1;
    }
    let after = rt.block_on(counters(&mut monitor));
    if let Err(error) = rt.block_on(monitor.close_connection()) {
        eprintln!("{id}: closing the CPU monitor failed: {error}");
    }
    let (before, after) = match (before, after) {
        (Ok(before), Ok(after)) => (before, after),
        (Err(error), _) | (_, Err(error)) => {
            eprintln!("{id}: SQL Server CPU not measured: {error}");
            return;
        }
    };
    let mut cpu = json!({"iterations": iterations, "wall_seconds": wall.as_secs_f64()});
    let mut measured = false;
    for (counter, before, after) in [
        ("server_cpu_seconds", before.workers_ms, after.workers_ms),
        (
            "server_process_cpu_seconds",
            before.process_ms,
            after.process_ms,
        ),
    ] {
        if before > 0 && after > 0 {
            cpu[counter] = json!((after - before) as f64 / 1000.0);
            measured = true;
        } else {
            eprintln!("{id}: {counter} not measured: SQL Server reports none");
        }
    }
    if measured {
        crate::record("server-cpu", id, cpu);
    }
}

async fn connect_monitor() -> Result<TdsClient, String> {
    let env = bench_env().ok_or("missing connection settings")?;
    let mut context = create_context();
    context.mars_enabled = false;
    TdsConnectionProvider {}
        .create_client(context, &env.datasource(), None)
        .await
        .map_err(|e| e.to_string())
}
