// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use mssql_tds::{
    connection::tds_client::{ResultSet, TdsClient},
    datatypes::column_values::ColumnValues,
};
use mssql_tds_bench::{bench_env, connect, criterion_config, mode, runtime};

fn query(tag: char, rows: i32, bytes: usize) -> String {
    format!(
        "SELECT value, CAST(REPLICATE('{tag}', {bytes}) AS VARBINARY({bytes})) \
         FROM GENERATE_SERIES(1, {rows}) ORDER BY value"
    )
}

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

fn overlap(c: &mut Criterion) {
    let env = bench_env();
    if !mode::require_server() && !mode::mars_enabled() {
        return; // Implicit all-target test discovery, not a measurement.
    }
    assert!(mode::mars_enabled(), "mars_overlap requires BENCH_MARS=on");
    let env = env.expect("mars_overlap requires a configured DB");
    let rt = runtime();
    // The loopback responder builds one TDS packet per result. Its smaller
    // fixture crosses several SMP windows instead; real SQL reads remain 256 KiB.
    let (rows, bytes) = if std::env::var("BENCH_NATIVE_FIXTURE").as_deref() == Ok("mock-smoke") {
        (16, 200)
    } else {
        (128, 2048)
    };
    let (left, right) = (query('L', rows, bytes), query('R', rows, bytes));
    let mut group = c.benchmark_group("mars_overlap");
    group.throughput(Throughput::Bytes(2 * rows as u64 * bytes as u64));
    group.bench_function("cold", |b| {
        b.iter_batched_ref(
            || {
                let client = rt.block_on(connect(&env));
                assert_eq!(client.mars_cached_session_count(), 0);
                client
            },
            |client| rt.block_on(interleave(client, &left, &right, rows, bytes)),
            BatchSize::PerIteration,
        );
    });
    group.bench_function("warm", |b| {
        let client = rt.block_on(connect(&env));
        rt.block_on(interleave(&client, &left, &right, rows, bytes));
        assert_eq!(client.mars_cached_session_count(), 2);
        b.iter(|| rt.block_on(interleave(&client, &left, &right, rows, bytes)));
    });
    group.finish();
}

criterion_group! { name = benches; config = criterion_config(); targets = overlap }
criterion_main!(benches);
