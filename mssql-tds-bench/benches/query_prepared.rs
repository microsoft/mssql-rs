// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Prepared-statement and batched-statement benchmarks over a single long-lived
//! connection (handshake cost excluded). Split out of the former monolithic
//! `query` bench binary so the perf-lab's per-binary candidate/baseline
//! interleaving keeps each benchmark's two measurements close together in time.
//!
//! - `prepared_execute`  — prepare once, execute many via `sp_execute`.
//! - `prepared_prepexec` — one-shot prepare+execute via `sp_prepexec`.
//! - `batched_statements` — three statements in one round-trip.
//! - `prepared_params/*` — repeat executes of one prepared statement with 1000
//!   bound values (see `mssql_tds_bench::prepared_params`).
//!
//! Built for `native-perf` (feature `mars-workloads`), the binary also counts
//! each workload's allocations, which the MARS gate's allocation ratchet
//! reads; the historical gate's builds install no counting allocator.

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use mssql_tds::connection::tds_client::{PreparedStatement, ResultSet};
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::datatypes::sqltypes::SqlType;
use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};
#[cfg(feature = "mars-workloads")]
use mssql_tds_bench::alloc::{CountingAlloc, record_allocations};
use mssql_tds_bench::prepared_params::{
    NVARCHAR_1000_REQUEST_BYTES, PARAM_WORKLOADS, execute_params,
};
use mssql_tds_bench::server_cpu::record_server_cpu;
use mssql_tds_bench::{
    bench_env, connect, criterion_config, drain, mode, record, runtime, try_connect,
};
use serde_json::json;

#[cfg(feature = "mars-workloads")]
#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

/// Builds without `native-perf`'s counting allocator count nothing.
#[cfg(not(feature = "mars-workloads"))]
fn record_allocations<T>(_: &str, _: u64, _: impl FnMut() -> T, _: impl FnMut(&mut T)) {}

fn prepared_execute(c: &mut Criterion) {
    let rt = runtime();
    if try_connect(&rt, "prepared_execute").is_none() {
        return;
    }
    let env = bench_env().expect("env present after successful probe");
    let mut client = rt.block_on(connect(&env));

    // Prepare once (un-measured) and reuse the handle for every measured
    // execution — the prepare-once/execute-many pattern that pooled clients and
    // ORMs use. Reusing one handle keeps server state constant so the
    // measurement isolates the `sp_execute` round-trip and row decode.
    let statement = rt.block_on(async {
        let decls = vec![RpcParameter::new(
            Some("@id".to_string()),
            StatusFlags::NONE,
            SqlType::Int(None),
        )];
        client
            .execute_sp_prepare_for_test("SELECT @id AS v".to_string(), decls, ())
            .await
            .expect("sp_prepare failed")
    });

    let mut run = || {
        rt.block_on(async {
            let params = vec![RpcParameter::new(
                Some("@id".to_string()),
                StatusFlags::NONE,
                SqlType::Int(Some(42)),
            )];
            client
                .execute_sp_execute_for_test(statement, None, Some(params), ())
                .await
                .expect("sp_execute failed");
            assert_eq!(drain(&mut client).await, 1);
        });
    };
    let mut measured = false;
    c.bench_function("prepared_execute", |b| {
        measured = true;
        b.iter(&mut run);
    });
    if measured {
        record_allocations("prepared_execute", 1000, || (), |_| run());
    }

    // Release the handle (un-measured).
    rt.block_on(async {
        client
            .execute_sp_unprepare_for_test(statement, ())
            .await
            .expect("sp_unprepare failed");
    });
}

fn prepared_prepexec(c: &mut Criterion) {
    let rt = runtime();
    if try_connect(&rt, "prepared_prepexec").is_none() {
        return;
    }
    let env = bench_env().expect("env present after successful probe");
    let mut client = rt.block_on(connect(&env));

    // Non-cached one-shot: each iteration prepares and executes in a single
    // round-trip via `sp_prepexec`, then releases the returned handle so server
    // state does not accumulate (unbounded prepared handles would drift the
    // measurement). This is the counterpart to `prepared_execute` — the extra
    // unprepare round-trip is the cost a client pays when it cannot cache.
    let mut run = || {
        rt.block_on(async {
            let params = vec![RpcParameter::new(
                Some("@id".to_string()),
                StatusFlags::NONE,
                SqlType::Int(Some(42)),
            )];
            let mut orphan = None;
            let (statement_id, _) = client
                .execute_sp_prepexec_for_test(
                    "SELECT @id AS v".to_string(),
                    params,
                    &mut orphan,
                    (),
                )
                .await
                .expect("sp_prepexec failed");
            assert_eq!(drain(&mut client).await, 1);
            client
                .execute_sp_unprepare_for_test(statement_id, ())
                .await
                .expect("sp_unprepare failed");
        });
    };
    let mut measured = false;
    c.bench_function("prepared_prepexec", |b| {
        measured = true;
        b.iter(&mut run);
    });
    if measured {
        record_allocations("prepared_prepexec", 1000, || (), |_| run());
    }
}

fn batched_statements(c: &mut Criterion) {
    let rt = runtime();
    if try_connect(&rt, "batched_statements").is_none() {
        return;
    }
    let env = bench_env().expect("env present after successful probe");
    let mut client = rt.block_on(connect(&env));

    let mut run = || {
        rt.block_on(async {
            client
                .execute("SELECT 1; SELECT 2; SELECT 3".to_string(), ())
                .await
                .expect("batch failed");
            assert_eq!(drain(&mut client).await, 3);
        });
    };
    let mut measured = false;
    c.bench_function("batched_statements", |b| {
        measured = true;
        b.iter(&mut run);
    });
    if measured {
        record_allocations("batched_statements", 1000, || (), |_| run());
    }
}

fn prepared_params(c: &mut Criterion) {
    let rt = runtime();
    if try_connect(&rt, "prepared_params").is_none() {
        return;
    }
    let env = bench_env().expect("env present after successful probe");
    let mut client = rt.block_on(connect(&env));

    let mut group = c.benchmark_group("prepared_params");
    for workload in &PARAM_WORKLOADS {
        let mut statement = PreparedStatement::new(workload.sql());
        let params = workload.params();

        // Prepare (`sp_prepexec`) and check the result once, un-measured, so
        // every measured call is an `sp_execute`.
        rt.block_on(async {
            execute_params(&mut client, &mut statement, params.clone()).await;
            let row = client.next_row().await.expect("next_row failed");
            assert!(
                matches!(row.as_deref(), Some([ColumnValues::Int(v)]) if *v == workload.expected),
                "{}: {row:?}",
                workload.name
            );
            assert_eq!(drain(&mut client).await, 0);
        });

        let mut run = |params: Vec<RpcParameter>| {
            rt.block_on(async {
                execute_params(&mut client, &mut statement, params).await;
                drain(&mut client).await;
            });
        };
        // Building the parameter list is the caller's cost, not the driver's.
        let mut measured = false;
        group.bench_function(workload.name, |b| {
            measured = true;
            b.iter_batched(|| params.clone(), &mut run, BatchSize::SmallInput);
        });
        if measured {
            let id = format!("prepared_params/{}", workload.name);
            record_allocations(
                &id,
                100,
                || params.clone(),
                |params| run(std::mem::take(params)),
            );
            record_server_cpu(&rt, &id, || params.clone(), &mut run);
            // What `native-perf`'s send-window model predicts this request's
            // waits for SQL Server's send credit from.
            if workload.name == "nvarchar_1000" && mode::mars_enabled() {
                record(
                    "model",
                    &id,
                    json!({"packet_size": client.packet_size(), "request_bytes": NVARCHAR_1000_REQUEST_BYTES}),
                );
            }
        }
    }
    group.finish();
}
criterion_group! {
    name = benches;
    config = criterion_config();
    targets =
        prepared_execute,
        prepared_prepexec,
        batched_statements,
        prepared_params
}
criterion_main!(benches);
