// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use mssql_tds::{
    connection::tds_client::{ResultSet, TdsClient},
    datatypes::{column_values::ColumnValues, row_writer::DiscardRowWriter},
};
use mssql_tds_bench::alloc::{CountingAlloc, record_allocations};
use mssql_tds_bench::{bench_env, connect, criterion_config, mode, runtime, tagged_rows_query};

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

fn check_row(row: &[ColumnValues], index: i32, tag: u8, size: usize) {
    assert!(
        matches!(row, [ColumnValues::Int(n), ColumnValues::Bytes(bytes)]
        if *n == index && bytes.len() == size && bytes[0] == tag)
    );
}

async fn interleave(client: &TdsClient, left_sql: &str, right_sql: &str, rows: i32, bytes: usize) {
    let (mut left, _) = client.execute_request(left_sql.into(), ()).await.unwrap();
    // Leave the left result unread while starting the right request.
    let (mut right, _) = client.execute_request(right_sql.into(), ()).await.unwrap();
    assert_eq!(client.active_mars_request_count(), 2);
    for index in 1..=rows {
        check_row(&left.next_row().await.unwrap().unwrap(), index, b'L', bytes);
        check_row(
            &right.next_row().await.unwrap().unwrap(),
            index,
            b'R',
            bytes,
        );
    }
    assert!(left.next_row().await.unwrap().is_none());
    assert!(right.next_row().await.unwrap().is_none());
    left.close_query().await.unwrap();
    right.close_query().await.unwrap();
}

/// Four requests of `client` read `sql` at once, each from its own task.
async fn parallel(client: &TdsClient, sql: &str, rows: usize) {
    let tasks: Vec<_> = (0..4)
        .map(|_| {
            let mut request = client.create_request().unwrap();
            let sql = sql.to_owned();
            tokio::spawn(async move {
                request.execute(sql, ()).await.unwrap();
                let mut read = 0;
                while request.next_row_into(&mut DiscardRowWriter).await.unwrap() {
                    read += 1;
                }
                request.close_query().await.unwrap();
                read
            })
        })
        .collect();
    for task in tasks {
        assert_eq!(task.await.unwrap(), rows);
    }
}

fn overlap(c: &mut Criterion) {
    let env = bench_env();
    if !mode::require_server() && !mode::mars_enabled() {
        return; // Implicit all-target test discovery, not a measurement.
    }
    assert!(mode::mars_enabled(), "mars_overlap requires BENCH_MARS=on");
    let env = env.expect("mars_overlap requires a configured DB");
    let rt = runtime();
    // The loopback responder builds one TDS packet per result. Its smaller
    // fixture crosses several SMP windows instead; real SQL reads remain 256 KiB
    // per overlapping request and 1 MiB per parallel one.
    let mock = std::env::var("BENCH_NATIVE_FIXTURE").as_deref() == Ok("mock-smoke");
    let (rows, bytes) = if mock { (16, 200) } else { (128, 2048) };
    let (parallel_rows, parallel_bytes) = if mock { (16, 200) } else { (5_000, 200) };
    let (left, right) = (
        tagged_rows_query('L', rows, bytes),
        tagged_rows_query('R', rows, bytes),
    );
    let parallel_sql = tagged_rows_query('P', parallel_rows, parallel_bytes);
    let mut group = c.benchmark_group("mars_overlap");
    group.throughput(Throughput::Bytes(2 * rows as u64 * bytes as u64));
    let cold_client = || {
        let client = rt.block_on(connect(&env));
        assert_eq!(client.mars_cached_session_count(), 0);
        client
    };
    let mut measured = false;
    group.bench_function("cold", |b| {
        measured = true;
        b.iter_batched_ref(
            cold_client,
            |client| rt.block_on(interleave(client, &left, &right, rows, bytes)),
            BatchSize::PerIteration,
        );
    });
    if measured {
        record_allocations("mars_overlap/cold", 10, cold_client, |client| {
            rt.block_on(interleave(client, &left, &right, rows, bytes))
        });
    }

    let mut measured = false;
    group.bench_function("warm", |b| {
        measured = true;
        let client = rt.block_on(connect(&env));
        rt.block_on(interleave(&client, &left, &right, rows, bytes));
        assert_eq!(client.mars_cached_session_count(), 2);
        b.iter(|| rt.block_on(interleave(&client, &left, &right, rows, bytes)));
    });
    if measured {
        let client = rt.block_on(connect(&env));
        rt.block_on(interleave(&client, &left, &right, rows, bytes));
        record_allocations(
            "mars_overlap/warm",
            20,
            || (),
            |_| rt.block_on(interleave(&client, &left, &right, rows, bytes)),
        );
    }

    group.throughput(Throughput::Bytes(
        4 * parallel_rows as u64 * parallel_bytes as u64,
    ));
    let mut measured = false;
    group.bench_function("parallel_4x", |b| {
        measured = true;
        let client = rt.block_on(connect(&env));
        rt.block_on(parallel(&client, &parallel_sql, parallel_rows));
        b.iter(|| rt.block_on(parallel(&client, &parallel_sql, parallel_rows)));
    });
    if measured {
        let client = rt.block_on(connect(&env));
        rt.block_on(parallel(&client, &parallel_sql, parallel_rows));
        record_allocations(
            "mars_overlap/parallel_4x",
            20,
            || (),
            |_| rt.block_on(parallel(&client, &parallel_sql, parallel_rows)),
        );
    }
    group.finish();
}

criterion_group! { name = benches; config = criterion_config(); targets = overlap }
criterion_main!(benches);
