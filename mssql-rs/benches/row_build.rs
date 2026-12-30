// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Server-free benchmark of `Row` construction from borrowed wire bytes through
//! `DriverRowWriter` (rows built and dropped), with and without reading the string columns.

use criterion::{Criterion, black_box, criterion_group, criterion_main};
use mssql_rs::bench_support::RowBuilder;

const ROWS: i32 = 1000;

fn bench_row_build(c: &mut Criterion) {
    let mut group = c.benchmark_group("row_build_1000");

    group.bench_function("strings_unread", |b| {
        let mut builder = RowBuilder::new();
        b.iter(|| {
            let mut rows = Vec::with_capacity(ROWS as usize);
            for i in 0..ROWS {
                rows.push(builder.build_row(i));
            }
            black_box(rows);
        });
    });

    group.bench_function("strings_read", |b| {
        let mut builder = RowBuilder::new();
        b.iter(|| {
            let mut rows = Vec::with_capacity(ROWS as usize);
            for i in 0..ROWS {
                let row = builder.build_row(i);
                for col in 0..4usize {
                    black_box(row.get::<&str, _>(col));
                }
                rows.push(row);
            }
            black_box(rows);
        });
    });

    group.bench_function("strings_read_owned", |b| {
        let mut builder = RowBuilder::new();
        b.iter(|| {
            let mut rows = Vec::with_capacity(ROWS as usize);
            for i in 0..ROWS {
                let row = builder.build_row(i);
                for col in 0..4usize {
                    black_box(row.get::<String, _>(col));
                }
                rows.push(row);
            }
            black_box(rows);
        });
    });

    group.bench_function("ints_read", |b| {
        let mut builder = RowBuilder::new();
        b.iter(|| {
            let mut rows = Vec::with_capacity(ROWS as usize);
            for i in 0..ROWS {
                let row = builder.build_row(i);
                for col in 4..8usize {
                    black_box(row.get::<i32, _>(col));
                }
                rows.push(row);
            }
            black_box(rows);
        });
    });

    #[cfg(feature = "serde")]
    group.bench_function("serde_int_only", |b| {
        #[derive(serde::Deserialize)]
        struct IntOnly {
            e: i32,
        }
        let mut builder = RowBuilder::new();
        b.iter(|| {
            let mut rows = Vec::with_capacity(ROWS as usize);
            for i in 0..ROWS {
                let row = builder.build_row(i);
                black_box(row.deserialize_borrowed::<IntOnly>().map(|r| r.e).ok());
                rows.push(row);
            }
            black_box(rows);
        });
    });

    group.finish();
}

criterion_group!(benches, bench_row_build);
criterion_main!(benches);
