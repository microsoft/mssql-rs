// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Legal sequences over two simultaneous HSTMTs on the same real MARS connection.

#![cfg_attr(not(test), no_main)]

use mssql_mock_tds::fuzz_support::{MARS_BATCHES, start_mars_fixture};
use mssqlodbc::api::{
    SQLCloseCursor, SQLExecDirectW, SQLFetch, SQLFreeStmt, SQLGetData, SQLMoreResults,
};
use mssqlodbc::fuzz_support::mars::{
    SQL_C_SLONG, SQL_CLOSE, SQL_NO_DATA, SQL_SUCCESS, SqlHandle, SqlLen, with_mars_statements,
};

struct Cursor {
    stmt: SqlHandle,
    batch: usize,
    next: Option<usize>,
}

impl Cursor {
    fn execute(&mut self) {
        let sql: Vec<u16> = MARS_BATCHES[self.batch].0.encode_utf16().collect();
        // SAFETY: stmt is live and sql contains exactly the given number of UTF-16 units.
        let rc =
            unsafe { SQLExecDirectW(self.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap()) };
        assert_eq!(rc, SQL_SUCCESS, "execute batch {}", self.batch);
        self.next = Some(0);
    }

    fn fetch(&mut self) {
        let index = self.next.unwrap();
        // SAFETY: the fixture owns stmt throughout the sequence.
        let rc = unsafe { SQLFetch(self.stmt) };
        if let Some(expected) = MARS_BATCHES[self.batch].1.get(index) {
            assert_eq!(
                rc, SQL_SUCCESS,
                "missing row {index} of batch {}",
                self.batch
            );
            let mut value = i32::MIN;
            let mut indicator: SqlLen = -1;
            let width = size_of::<i32>() as SqlLen;
            // SAFETY: both outputs are live, correctly sized, and only borrowed for this call.
            let rc = unsafe {
                SQLGetData(
                    self.stmt,
                    1,
                    SQL_C_SLONG,
                    (&raw mut value).cast(),
                    width,
                    &raw mut indicator,
                )
            };
            assert_eq!(rc, SQL_SUCCESS);
            assert_eq!(
                (value, indicator),
                (*expected, width),
                "batch {}, row {index}",
                self.batch
            );
            self.next = Some(index + 1);
        } else {
            assert_eq!(rc, SQL_NO_DATA);
            self.finish(6);
        }
    }

    fn finish(&mut self, op: u8) {
        // SAFETY: the generator calls this only with an open cursor on a live HSTMT.
        unsafe {
            match op & 14 {
                4 => assert_eq!(SQLCloseCursor(self.stmt), SQL_SUCCESS),
                12 => assert_eq!(SQLFreeStmt(self.stmt, SQL_CLOSE), SQL_SUCCESS),
                _ => assert_eq!(SQLMoreResults(self.stmt), SQL_NO_DATA),
            }
        }
        self.next = None;
        self.batch ^= 2;
    }

    fn drain(&mut self) {
        while self.next.is_some() {
            self.fetch();
        }
    }
}

fn exercise(data: &[u8]) {
    let (&shape, steps) = data.split_first().unwrap_or((&0, &[]));
    let wire = with_mars_statements(
        || start_mars_fixture(shape),
        |stmts, reserved_statements| {
            let mut cursors = [0, 1].map(|i| Cursor {
                stmt: stmts[i],
                batch: i,
                next: None,
            });
            let first = usize::from((shape >> 3) & 1);
            for i in [first, first ^ 1] {
                cursors[i].execute();
            }
            assert_eq!(
                reserved_statements(),
                2,
                "both result streams must still be live"
            );
            for i in [first ^ 1, first] {
                cursors[i].fetch();
            }

            for &op in steps.iter().take(24) {
                let cursor = &mut cursors[usize::from(op & 1)];
                match (cursor.next, op & 6) {
                    (None, _) => cursor.execute(),
                    (Some(_), 4 | 6) => cursor.finish(op),
                    (Some(_), _) => cursor.fetch(),
                }
            }
            for cursor in &mut cursors {
                cursor.drain();
            }
            cursors[first].execute();
            cursors[first].drain();
        },
    )
    .expect("join in-process SMP peer");
    assert!(
        wire.opened_sids.len() >= 2,
        "both statements must use SMP sessions"
    );
    assert_ne!(wire.opened_sids[0], wire.opened_sids[1]);
}

#[cfg(not(test))]
libfuzzer_sys::fuzz_target!(|data: &[u8]| exercise(data));

#[cfg(test)]
#[test]
fn retained_operations() {
    exercise(include_bytes!(
        "../seeds/fuzz_mars_statements/close-and-reexecute"
    ));
    exercise(include_bytes!(
        "../seeds/fuzz_mars_statements/reverse-exhaustion"
    ));
}

#[cfg(test)]
#[test]
fn generated_interleavings() {
    let mut input = *include_bytes!("../seeds/fuzz_mars_statements/close-and-reexecute");
    for shape in 0..16 {
        input[0] = shape;
        input[1..25].rotate_left(1);
        for op in 0..16 {
            input[1] = op;
            exercise(&input);
        }
    }
}
