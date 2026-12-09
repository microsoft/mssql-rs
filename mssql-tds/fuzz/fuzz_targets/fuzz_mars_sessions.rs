// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Generate legal open/read/close/reuse sequences on the production SMP driver.

#![cfg_attr(not(test), no_main)]

use std::sync::LazyLock;
use std::time::Duration;

use mssql_mock_tds::fuzz_support::{MARS_BATCHES, start_mars_fixture};
use mssql_tds::connection::mars::TdsRequest;
use mssql_tds::connection::tds_client::{ResultSet, StatementResult};
use mssql_tds::datatypes::column_values::ColumnValues;
use tokio::runtime::{Builder, Runtime};

static RUNTIME: LazyLock<Runtime> =
    LazyLock::new(|| Builder::new_current_thread().enable_time().build().unwrap());

struct Cursor {
    request: TdsRequest,
    batch: usize,
    next: Option<usize>,
}

impl Cursor {
    async fn execute(&mut self) {
        assert_eq!(
            self.request
                .execute(MARS_BATCHES[self.batch].0.to_owned(), ())
                .await
                .unwrap(),
            StatementResult::Rows
        );
        self.next = Some(0);
    }

    async fn fetch(&mut self) {
        let index = self.next.unwrap();
        let row = self.request.next_row().await.unwrap();
        if let Some(expected) = MARS_BATCHES[self.batch].1.get(index) {
            let Some([ColumnValues::Int(value)]) = row.as_deref() else {
                panic!(
                    "batch {}, row {index}: expected one INT, got {row:?}",
                    self.batch
                );
            };
            assert_eq!(value, expected, "batch {}, row {index}", self.batch);
            self.next = Some(index + 1);
        } else {
            assert!(row.is_none(), "extra row on batch {}", self.batch);
            self.close().await;
        }
    }

    async fn close(&mut self) {
        self.request.close_query().await.unwrap();
        self.next = None;
        self.batch ^= 2;
    }

    async fn drain(&mut self) {
        while self.next.is_some() {
            self.fetch().await;
        }
    }
}

async fn run(data: &[u8]) {
    let (&shape, steps) = data.split_first().unwrap_or((&0, &[]));
    let (mut client, peer) = start_mars_fixture(shape);
    let mut cursors = [0, 1].map(|batch| Cursor {
        request: client.create_request().unwrap(),
        batch,
        next: None,
    });
    let first = usize::from((shape >> 3) & 1);
    for i in [first, first ^ 1] {
        cursors[i].execute().await;
    }
    assert_eq!(client.active_mars_request_count(), 2);
    for i in [first ^ 1, first] {
        cursors[i].fetch().await;
    }

    for &op in steps.iter().take(24) {
        let cursor = &mut cursors[usize::from(op & 1)];
        match (cursor.next, op & 6) {
            (None, _) => cursor.execute().await,
            (Some(_), 4) => cursor.close().await,
            (Some(_), 6) => cursor.drain().await,
            (Some(_), _) => cursor.fetch().await,
        }
        let active = cursors.iter().filter(|c| c.next.is_some()).count();
        assert_eq!(client.active_mars_request_count(), active);
        assert_eq!(client.mars_cached_session_count(), 2 - active);
    }

    for cursor in &mut cursors {
        cursor.drain().await;
    }
    assert_eq!(client.active_mars_request_count(), 0);
    assert_eq!(client.mars_cached_session_count(), 2);
    // Reuse a cached session after the interleave; a stale tail must not
    // become the new execution's first row.
    cursors[first].execute().await;
    cursors[first].drain().await;
    client.try_revoke_if_idle().unwrap();
    client.close_connection().await.unwrap();
    assert_eq!(client.mars_cached_session_count(), 0);

    let wire = peer.await.unwrap();
    assert_eq!(wire.smp_syn_count, 2);
    assert_eq!(wire.opened_sids.len(), 2);
    assert_ne!(wire.opened_sids[0], wire.opened_sids[1]);
    assert_eq!(wire.smp_fin_count, 2);
}

fn exercise(data: &[u8]) {
    RUNTIME.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), run(data))
            .await
            .expect("bounded MARS sequence stalled")
    });
}

#[cfg(not(test))]
libfuzzer_sys::fuzz_target!(|data: &[u8]| exercise(data));

#[cfg(test)]
#[test]
fn retained_sequences() {
    exercise(include_bytes!(
        "../seeds/fuzz_mars_sessions/split-window-reuse"
    ));
    exercise(include_bytes!("../seeds/fuzz_mars_sessions/reverse-drain"));
}

#[cfg(test)]
#[test]
fn generated_interleavings() {
    let mut input = *include_bytes!("../seeds/fuzz_mars_sessions/split-window-reuse");
    for shape in 0..16 {
        input[0] = shape;
        input[1..25].rotate_left(1);
        for op in 0..8 {
            input[1] = op;
            exercise(&input);
        }
    }
}
