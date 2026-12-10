// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! One request at a time, measured with MARS off on the client itself and with
//! MARS on through a request, the path MARS adds: `tiny_cmd` is a `SELECT 1`
//! round trip, `big_result` a 4 MiB read and `big_send` a 1 MiB batch. Each
//! measurement is followed by a count of its allocations per iteration and,
//! when `native-perf` asks, a pass recording SQL Server's CPU.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use mssql_tds::connection::tds_client::{TdsClient, TdsRequest};
use mssql_tds::datatypes::row_writer::DiscardRowWriter;
use mssql_tds_bench::alloc::{CountingAlloc, record_allocations};
use mssql_tds_bench::server_cpu::record_server_cpu;
use mssql_tds_bench::{criterion_config, mode, record, runtime, tagged_rows_query, try_connect};
use serde_json::json;

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

/// About 4 MiB, the read the `MC-SMP 3.1.3.1` receive-window entry of
/// `docs/protocols/spec-ambiguities.md` measures.
const RESULT_ROWS: usize = 20_000;
const RESULT_BYTES: usize = 200;

/// Where a workload runs: the client, or a MARS request of it.
struct Target {
    client: TdsClient,
    request: Option<TdsRequest>,
}

impl Target {
    /// Runs `sql` and reads its rows without keeping them, returning how many.
    async fn run(&mut self, sql: &str) -> usize {
        let mut rows = 0;
        match &mut self.request {
            Some(request) => {
                request.execute(sql.to_owned(), ()).await.unwrap();
                while request.next_row_into(&mut DiscardRowWriter).await.unwrap() {
                    rows += 1;
                }
                request.close_query().await.unwrap();
            }
            None => {
                self.client.execute(sql.to_owned(), ()).await.unwrap();
                while self
                    .client
                    .next_row_into(&mut DiscardRowWriter)
                    .await
                    .unwrap()
                {
                    rows += 1;
                }
                self.client.close_query().await.unwrap();
            }
        }
        rows
    }
}

fn workloads(c: &mut Criterion) {
    let rt = runtime();
    let Some(client) = try_connect(&rt, "mars_workloads") else {
        return;
    };
    let request = mode::mars_enabled().then(|| client.create_request().unwrap());
    let mut target = Target { client, request };
    let big_send = format!("SELECT 0 /*{}*/", "p".repeat(512 * 1024));
    let sent_bytes = 2 * big_send.encode_utf16().count() as u64;
    let cases = [
        (
            "tiny_cmd",
            "SELECT 1".to_owned(),
            1,
            Throughput::Elements(1),
            1000,
        ),
        (
            "big_result",
            tagged_rows_query('B', RESULT_ROWS, RESULT_BYTES),
            RESULT_ROWS,
            Throughput::Bytes((RESULT_ROWS * RESULT_BYTES) as u64),
            10,
        ),
        ("big_send", big_send, 1, Throughput::Bytes(sent_bytes), 20),
    ];

    let mut group = c.benchmark_group("mars_workloads");
    for (name, sql, rows, throughput, counted_iterations) in cases {
        group.throughput(throughput);
        let mut measured = false;
        group.bench_function(name, |b| {
            measured = true;
            b.iter(|| assert_eq!(rt.block_on(target.run(&sql)), rows));
        });
        if measured {
            let id = format!("mars_workloads/{name}");
            record_allocations(
                &id,
                counted_iterations,
                || (),
                |_| assert_eq!(rt.block_on(target.run(&sql)), rows),
            );
            record_server_cpu(
                &rt,
                &id,
                || (),
                |()| assert_eq!(rt.block_on(target.run(&sql)), rows),
            );
            // What `native-perf`'s send-window model predicts this batch's waits
            // for SQL Server's send credit from.
            if name == "big_send" && mode::mars_enabled() {
                record(
                    "model",
                    &id,
                    json!({"packet_size": target.client.packet_size(), "batch_text_bytes": sent_bytes}),
                );
            }
        }
    }
    group.finish();

    let Target {
        mut client,
        request,
    } = target;
    drop(request);
    rt.block_on(client.close_connection()).unwrap();
}

criterion_group! { name = benches; config = criterion_config(); targets = workloads }
criterion_main!(benches);
