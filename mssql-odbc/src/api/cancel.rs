// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of `SQLCancel`.
//!
//! Against a statement executing on another thread, `SQLCancel` asks the server
//! to abandon the running command. In "Need Data" it abandons the parked
//! data-at-execution sequence; otherwise it performs `SQLFreeStmt(SQL_CLOSE)`
//! and reports `01S05`. Cross-thread cancellation signals
//! first, then waits for the interrupted call to finish settlement and release
//! its client and statement state. Diagnostics belong to the interrupted call.

use tracing::{debug, error};

use super::exec_common::finish_dae_unwind;
use super::sqlstate::{WARN_CANCEL_TREATED_AS_CLOSE, post_diag};
use crate::api::odbc_types::{
    SQL_ERROR, SQL_INVALID_HANDLE, SQL_SUCCESS, SQL_SUCCESS_WITH_INFO, SqlHandle, SqlReturn,
};
use crate::error::free_errors;
use crate::handles::stmt::STMT_STATE_EXEC_STARTED;
use crate::handles::{HandleType, StmtHandle, handle_from_raw, process_is_shutting_down};

/// Cancels processing on a statement.
///
/// When the statement is awaiting data-at-execution input, the parked request
/// is discarded and the statement returns to its prepared state, which is what
/// the ODBC spec requires: "the application can then call `SQLExecute` or
/// `SQLExecDirect` again".
///
/// # Safety
/// - `statement_handle` must be a valid `STMT` handle allocated by
///   `SQLAllocHandle`.
pub(crate) unsafe fn sql_cancel(statement_handle: SqlHandle) -> SqlReturn {
    crate::ffi_entry!(
        "SQLCancel",
        statement_handle,
        debug!(?statement_handle, "SQLCancel called"),
        unsafe { sql_cancel_impl(statement_handle) }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`.
unsafe fn sql_cancel_impl(statement_handle: SqlHandle) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLCancel: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(
        stmt.object_type,
        HandleType::Stmt,
        "SQLCancel: handle is not a STMT"
    );
    sql_cancel_safe(statement_handle, stmt)
}

fn sql_cancel_safe(statement_handle: SqlHandle, stmt: &StmtHandle) -> SqlReturn {
    let cancellation = match stmt.cancel_operation() {
        Ok(cancellation) => cancellation,
        Err(rc) => return rc,
    };
    debug!(
        interrupted = cancellation.interrupted,
        "SQLCancel: target settled"
    );
    if cancellation.interrupted {
        return SQL_SUCCESS;
    }
    let (client, vector_dimensions) = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLCancel: stmt mutex poisoned");
            return SQL_ERROR;
        };
        if stmt_state.dae.is_none() {
            let rc =
                super::close_cursor::free_stmt_close_locked(statement_handle, stmt, stmt_state);
            if !matches!(rc, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO) {
                return rc;
            }
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLCancel: stmt mutex poisoned");
                return SQL_ERROR;
            };
            post_diag(&mut stmt_state, WARN_CANCEL_TREATED_AS_CLOSE);
            return SQL_SUCCESS_WITH_INFO;
        }
        if stmt_state
            .dae
            .as_ref()
            .is_some_and(|dae| dae.call_in_flight())
        {
            return SQL_SUCCESS;
        }
        free_errors(&mut stmt_state);
        let vector_dimensions = stmt_state
            .dae
            .as_mut()
            .map(|dae| std::mem::take(&mut dae.vector_dimensions))
            .unwrap_or_default();
        let client = stmt_state.take_dae();
        stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
        (client, vector_dimensions)
    };

    if let Some(client) = client.as_ref() {
        vector_dimensions.restore_if_unsent(stmt, client);
    }
    debug!("SQLCancel: abandoning data-at-execution sequence");
    finish_dae_unwind(
        stmt.parent_dbc(),
        statement_handle,
        client,
        process_is_shutting_down(),
    );

    SQL_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::SQL_INVALID_HANDLE;
    use crate::handles::stmt::{DaeParam, DaeState, STMT_STATE_EXEC_STARTED};
    use crate::handles::wire::{LeaseReturn, WireOwner};
    use crate::test_support::TestHandles;
    use mssql_tds::test_client_support::tds_client_from_tokens;

    fn dae_with_one_param(cursor: Option<usize>) -> DaeState {
        DaeState::for_test(
            vec![DaeParam::unbounded(0, std::ptr::null_mut(), None)],
            cursor,
        )
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        assert_eq!(SQL_INVALID_HANDLE, unsafe {
            sql_cancel(std::ptr::null_mut())
        });
    }

    #[test]
    fn idle_cancel_reports_free_stmt_close_and_replaces_stale_diagnostics() {
        use crate::api::odbc_types::SQL_SUCCESS_WITH_INFO;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner
            .lock()
            .unwrap()
            .diag_records
            .push(crate::error::DiagRecord::new(*b"HY008", 0, "stale error"));
        for _ in 0..2 {
            assert_eq!(SQL_SUCCESS_WITH_INFO, unsafe {
                crate::api::SQLCancel(h.stmt)
            });
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records.len(), 1);
            assert_eq!(state.diag_records[0].sql_state, *b"01S05");
            assert_eq!(state.diag_records[0].native_error, 0);
            assert!(
                state.diag_records[0]
                    .message
                    .ends_with("Cancel treated as FreeStmt/Close")
            );
        }
    }

    /// After the close, the result metadata readers report what msodbcsql 18.6.2.1
    /// does for an unprepared statement (`HY007`, and `07005` for
    /// `SQLDescribeCol`); a prepared one keeps `HY010` until this driver
    /// describes it from the server (AB#52131).
    #[test]
    fn idle_cancel_closes_cursor_and_releases_connection_like_free_stmt() {
        use crate::api::odbc_types::*;
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        for prepared in [false, true] {
            for cancel in [false, true] {
                for fetched in [0, 1, 3] {
                    let mut h = TestHandles::with_env_dbc_stmt();
                    let other = h.alloc_extra_stmt();
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                    let dbc = stmt.parent_dbc();
                    let rows = (1..=3)
                        .map(|n| Row::new(vec![ColumnValue::Int(n)]))
                        .collect();
                    let _server = crate::test_support::connect_mock_server(
                        dbc,
                        "SELECT 1",
                        QueryResponse::new(vec![ColumnDefinition::new("", SqlDataType::Int)], rows),
                    );
                    let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
                    let sql_len = i32::try_from(sql.len()).unwrap();
                    let exec = |handle| unsafe {
                        crate::api::SQLExecDirectW(handle, sql.as_ptr(), sql_len)
                    };
                    let run = || {
                        if prepared {
                            unsafe { crate::api::SQLExecute(h.stmt) }
                        } else {
                            exec(h.stmt)
                        }
                    };
                    if prepared {
                        assert_eq!(SQL_SUCCESS, unsafe {
                            crate::api::SQLPrepareW(h.stmt, sql.as_ptr(), sql_len)
                        });
                    }
                    assert_eq!(SQL_SUCCESS, run());
                    for _ in 0..fetched {
                        assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
                    }
                    if fetched < 3 {
                        assert_eq!(SQL_ERROR, exec(other));
                        assert_eq!(
                            dbc.inner.lock().unwrap().wire.statement_owner(),
                            Some(h.stmt)
                        );
                    } else {
                        assert_eq!(SQL_NO_DATA, unsafe { crate::api::SQLFetch(h.stmt) });
                    }

                    if cancel {
                        assert_eq!(SQL_SUCCESS_WITH_INFO, unsafe {
                            crate::api::SQLCancel(h.stmt)
                        });
                        assert_eq!(
                            stmt.inner.lock().unwrap().diag_records[0].sql_state,
                            *b"01S05"
                        );
                    } else {
                        assert_eq!(SQL_SUCCESS, unsafe {
                            crate::api::SQLFreeStmt(h.stmt, SQL_CLOSE)
                        });
                    }
                    assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
                    let only_state = || {
                        let state = stmt.inner.lock().unwrap();
                        let [record] = state.diag_records.as_slice() else {
                            panic!("expected one record: {:?}", state.diag_records);
                        };
                        record.sql_state
                    };
                    let (not_prepared, not_cursor) = if prepared {
                        (*b"HY010", *b"HY010")
                    } else {
                        (*b"HY007", *b"07005")
                    };
                    let mut columns = -1;
                    assert_eq!(SQL_ERROR, unsafe {
                        crate::api::SQLNumResultCols(h.stmt, &mut columns)
                    });
                    assert_eq!(columns, -1);
                    assert_eq!(only_state(), not_prepared);
                    let mut data_type = 0;
                    assert_eq!(SQL_ERROR, unsafe {
                        crate::api::SQLDescribeColW(
                            h.stmt,
                            1,
                            std::ptr::null_mut(),
                            0,
                            std::ptr::null_mut(),
                            &mut data_type,
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                        )
                    });
                    assert_eq!(only_state(), not_cursor);
                    let mut count = -1;
                    assert_eq!(SQL_ERROR, unsafe {
                        crate::api::SQLColAttributeW(
                            h.stmt,
                            0,
                            SQL_DESC_COUNT,
                            std::ptr::null_mut(),
                            0,
                            std::ptr::null_mut(),
                            &mut count,
                        )
                    });
                    assert_eq!(count, -1);
                    assert_eq!(only_state(), not_prepared);
                    assert_eq!(SQL_ERROR, unsafe { crate::api::SQLFetch(h.stmt) });
                    assert_eq!(only_state(), *b"24000");
                    assert_eq!(SQL_SUCCESS, exec(other));
                    assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(other) });
                    assert_eq!(SQL_SUCCESS, unsafe {
                        crate::api::SQLFreeStmt(other, SQL_CLOSE)
                    });
                    assert_eq!(SQL_SUCCESS, run());
                    columns = -1;
                    assert_eq!(SQL_SUCCESS, unsafe {
                        crate::api::SQLNumResultCols(h.stmt, &mut columns)
                    });
                    assert_eq!(columns, 1);
                }
            }
        }
    }

    /// msodbcsql's close cancels the unread tail and reports none of its
    /// errors (measured on 18.6.2.1: `SQL_SUCCESS`, no records). An error a
    /// fetch already read ahead and deferred to the cursor is still reported.
    #[test]
    fn idle_cancel_discards_tail_errors_but_reports_deferred_fetch_errors() {
        use crate::api::odbc_types::*;
        use mssql_tds::test_client_support::{
            done_select_no_more, sql_error, tds_client_from_int_rows_with_trailing_tokens,
        };

        for deferred in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let dbc = stmt.parent_dbc();
            dbc.inner.lock().unwrap().wire.put_client_for_test(
                tds_client_from_int_rows_with_trailing_tokens(
                    vec![vec![1]],
                    vec![
                        sql_error(50000, 16, "trailing close error"),
                        done_select_no_more(),
                    ],
                ),
            );
            let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
            });
            if deferred {
                assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
                assert!(stmt.inner.lock().unwrap().pending_fetch_error.is_some());
                assert_eq!(SQL_ERROR, unsafe { crate::api::SQLCancel(h.stmt) });
            } else {
                assert_eq!(SQL_SUCCESS_WITH_INFO, unsafe {
                    crate::api::SQLCancel(h.stmt)
                });
            }
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records.len(), 1);
            if deferred {
                assert_eq!(state.diag_records[0].sql_state, *b"42000");
                assert_eq!(state.diag_records[0].native_error, 50000);
                assert!(
                    state.diag_records[0]
                        .message
                        .contains("trailing close error")
                );
            } else {
                assert_eq!(state.diag_records[0].sql_state, *b"01S05");
            }
            drop(state);
            assert!(
                !dbc.inner
                    .lock()
                    .unwrap()
                    .wire
                    .client()
                    .unwrap()
                    .is_connection_dead()
            );
        }
    }

    #[test]
    fn idle_cancel_discards_tail_info() {
        use crate::api::odbc_types::*;
        use mssql_tds::test_client_support::{
            done_select_no_more, info, tds_client_from_int_rows_with_trailing_tokens,
        };

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.parent_dbc()
            .inner
            .lock()
            .unwrap()
            .wire
            .put_client_for_test(tds_client_from_int_rows_with_trailing_tokens(
                vec![vec![1]],
                vec![info(50000, 10, "close info"), done_select_no_more()],
            ));
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
        });
        assert_eq!(SQL_SUCCESS_WITH_INFO, unsafe {
            crate::api::SQLCancel(h.stmt)
        });
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(state.diag_records[0].sql_state, *b"01S05");
    }

    #[test]
    fn idle_cancel_of_exhausted_cursor_does_not_drain_another_statement() {
        use crate::api::odbc_types::*;
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let mut h = TestHandles::with_env_dbc_stmt();
        let other = h.alloc_extra_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = stmt.parent_dbc();
        let _server = crate::test_support::connect_mock_server(
            dbc,
            "SELECT 1",
            QueryResponse::new(
                vec![ColumnDefinition::new("", SqlDataType::Int)],
                (1..=3)
                    .map(|n| Row::new(vec![ColumnValue::Int(n)]))
                    .collect(),
            ),
        );
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
        for handle in [h.stmt, other] {
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLExecDirectW(handle, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
            });
            if handle == h.stmt {
                for _ in 0..3 {
                    assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(handle) });
                }
                assert_eq!(SQL_NO_DATA, unsafe { crate::api::SQLFetch(handle) });
            }
        }
        assert_eq!(SQL_SUCCESS_WITH_INFO, unsafe {
            crate::api::SQLCancel(h.stmt)
        });
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(other)
        );
        for expected in 1..=3 {
            assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(other) });
            let mut value = 0i32;
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLGetData(
                    other,
                    1,
                    SQL_C_LONG,
                    (&mut value as *mut i32).cast(),
                    4,
                    std::ptr::null_mut(),
                )
            });
            assert_eq!(value, expected);
        }
        assert_eq!(SQL_NO_DATA, unsafe { crate::api::SQLFetch(other) });
    }

    #[test]
    fn exhausted_cursor_cleanup_does_not_take_a_dbc_operations_client() {
        use crate::api::odbc_types::*;
        use crate::api::txn::{release_dbc_client, try_claim_idle_dbc_client};
        use mssql_mock_tds::QueryResponse;

        for cancel in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let dbc = stmt.parent_dbc();
            let _server = crate::test_support::connect_mock_server(
                dbc,
                "SELECT 1",
                QueryResponse::select_one(),
            );
            let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
            let exec = || unsafe {
                crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
            };
            assert_eq!(SQL_SUCCESS, exec());
            assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
            assert_eq!(SQL_NO_DATA, unsafe { crate::api::SQLFetch(h.stmt) });
            assert!(stmt.inner.lock().unwrap().batch_exhausted);
            let (client, _, _) = try_claim_idle_dbc_client(dbc).unwrap();
            let rc = unsafe {
                if cancel {
                    crate::api::SQLCancel(h.stmt)
                } else {
                    crate::api::SQLFreeStmt(h.stmt, SQL_CLOSE)
                }
            };
            assert!(
                dbc.inner
                    .lock()
                    .unwrap()
                    .wire
                    .is_leased_to(WireOwner::Connection)
            );
            assert!(release_dbc_client(dbc, client));
            assert_eq!(
                rc,
                if cancel {
                    SQL_SUCCESS_WITH_INFO
                } else {
                    SQL_SUCCESS
                }
            );
            {
                let state = stmt.inner.lock().unwrap();
                assert!(!state.has_state(crate::handles::stmt::STMT_STATE_CURSOR_OPEN));
                if cancel {
                    assert_eq!(state.diag_records.len(), 1);
                    assert_eq!(state.diag_records[0].sql_state, *b"01S05");
                }
            }
            assert_eq!(SQL_SUCCESS, exec());
            assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        }
    }

    #[test]
    fn cancel_clears_need_data_and_restores_prepared_plan() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_EXEC_STARTED);
            let mut dae = dae_with_one_param(None);
            dae.progress.bytes_sent = 3;
            state.dae = Some(dae);
        }

        assert_eq!(SQL_SUCCESS, unsafe { sql_cancel(h.stmt) });

        let state = stmt.inner.lock().unwrap();
        assert!(!state.needs_data());
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
    }

    #[test]
    fn parked_dae_cancel_waits_for_a_brief_stmt_lock_holder() {
        use std::time::Duration;
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_EXEC_STARTED);
            state.dae = Some(dae_with_one_param(None));
        }
        let parked = {
            let mut dbc = stmt.parent_dbc().inner.lock().unwrap();
            dbc.wire
                .put_client_for_test(tds_client_from_tokens(Vec::new()));
            dbc.wire.take_lease_for_test(h.stmt)
        };
        std::thread::scope(|scope| {
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let _state = stmt.inner.lock().unwrap();
                locked_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(100));
            });
            locked_rx.recv().unwrap();
            assert_eq!(SQL_SUCCESS, unsafe { sql_cancel(h.stmt) });
        });
        {
            let state = stmt.inner.lock().unwrap();
            assert!(!state.needs_data());
            assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
        }
        assert!(stmt.parent_dbc().return_lease(parked, LeaseReturn::Release));
    }

    #[test]
    fn cancel_during_in_flight_dae_call_preserves_state_and_diagnostics() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_EXEC_STARTED);
            let mut dae = dae_with_one_param(Some(0));
            dae.set_call_in_flight(true);
            state.dae = Some(dae);
            state.diag_records.push(crate::error::DiagRecord::new(
                *b"01000",
                42,
                "owned by the executing call",
            ));
        }

        assert_eq!(SQL_SUCCESS, unsafe { sql_cancel(h.stmt) });

        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(state.diag_records[0].sql_state, *b"01000");
        assert_eq!(state.diag_records[0].native_error, 42);
        // The sequence is untouched, so the owning thread can still finish it.
        assert!(state.needs_data());
    }

    #[test]
    fn idle_cancel_waits_for_stmt_lock_then_closes_cursor_and_releases_connection() {
        use crate::api::odbc_types::*;
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        use std::sync::mpsc;
        use std::time::Duration;

        let mut h = TestHandles::with_env_dbc_stmt();
        let other = h.alloc_extra_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = stmt.parent_dbc();
        let _server = crate::test_support::connect_mock_server(
            dbc,
            "SELECT 1",
            QueryResponse::new(
                vec![ColumnDefinition::new("", SqlDataType::Int)],
                (1..=3)
                    .map(|n| Row::new(vec![ColumnValue::Int(n)]))
                    .collect(),
            ),
        );
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
        let exec = |handle| unsafe {
            crate::api::SQLExecDirectW(handle, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
        };
        assert_eq!(SQL_SUCCESS, exec(h.stmt));
        assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        assert_eq!(SQL_ERROR, exec(other));
        let raw = h.stmt as usize;
        std::thread::scope(|scope| {
            let state = stmt.inner.lock().unwrap();
            let (started_tx, started_rx) = mpsc::channel();
            let (finished_tx, finished_rx) = mpsc::channel();
            let worker = scope.spawn(move || {
                started_tx.send(()).unwrap();
                let rc = unsafe { crate::api::SQLCancel(raw as SqlHandle) };
                finished_tx.send(rc).unwrap();
            });
            started_rx.recv().unwrap();
            let waiting = finished_rx.recv_timeout(Duration::from_millis(100));
            drop(state);
            let rc = finished_rx.recv_timeout(Duration::from_secs(5));
            worker.join().unwrap();
            assert_eq!(waiting, Err(mpsc::RecvTimeoutError::Timeout));
            assert_eq!(rc.unwrap(), SQL_SUCCESS_WITH_INFO);
        });
        {
            let state = stmt.inner.lock().unwrap();
            assert!(!state.has_state(crate::handles::stmt::STMT_STATE_CURSOR_OPEN));
            assert_eq!(state.diag_records.len(), 1);
            assert_eq!(state.diag_records[0].sql_state, *b"01S05");
        }
        assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
        assert_eq!(SQL_SUCCESS, exec(other));
        assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(other) });
    }

    #[test]
    fn fresh_execution_does_not_inherit_idle_or_previous_cancellation() {
        use mssql_mock_tds::QueryResponse;
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use std::time::Duration;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = stmt.parent_dbc();
        let _server = crate::test_support::connect_mock_server(
            dbc,
            "SELECT 1",
            QueryResponse::select_one().with_delay(Duration::from_millis(100)),
        );
        assert_eq!(SQL_SUCCESS_WITH_INFO, unsafe {
            crate::api::SQLCancel(h.stmt)
        });
        let previous = stmt.new_execution_cancel().unwrap();
        assert_eq!(SQL_SUCCESS_WITH_INFO, unsafe {
            crate::api::SQLCancel(h.stmt)
        });
        let fresh = stmt.new_execution_cancel().unwrap();
        // A late signal through the previous execution must remain isolated.
        previous.cancel();
        let mut client = dbc.inner.lock().unwrap().wire.take_lease_for_test(h.stmt);
        dbc.runtime.block_on(async {
            client
                .execute("SELECT 1".to_string(), ExecuteOptions::new().cancel(&fresh))
                .await
                .unwrap();
            client.close_query().await.unwrap();
        });
        assert!(dbc.return_lease(client, LeaseReturn::Release));
    }

    #[test]
    fn cancellation_during_buffered_dae_calls_unwinds_before_returning() {
        use crate::api::odbc_types::*;
        use std::time::{Duration, Instant};

        for phase in ["put", "empty_put", "null_put", "first_param", "next_param"] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let dbc = stmt.parent_dbc();
            let _server = crate::test_support::connect_mock_server(
                dbc,
                "SELECT 1",
                mssql_mock_tds::QueryResponse::select_one(),
            );
            let sql: Vec<u16> = "SELECT ? + ?".encode_utf16().collect();
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLPrepareW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
            });
            let mut indicators = [SQL_DATA_AT_EXEC; 2];
            let mut tokens = [0u8; 2];
            for index in 0..2 {
                assert_eq!(SQL_SUCCESS, unsafe {
                    crate::api::SQLBindParameter(
                        h.stmt,
                        (index + 1) as u16,
                        SQL_PARAM_INPUT,
                        SQL_C_CHAR,
                        SQL_INTEGER,
                        10,
                        0,
                        tokens.as_mut_ptr().add(index).cast(),
                        0,
                        indicators.as_mut_ptr().add(index),
                    )
                });
            }
            assert_eq!(SQL_NEED_DATA, unsafe { crate::api::SQLExecute(h.stmt) });
            let mut token = std::ptr::null_mut();
            if phase != "first_param" {
                assert_eq!(SQL_NEED_DATA, unsafe {
                    crate::api::SQLParamData(h.stmt, &mut token)
                });
            }
            let mut value = b'7';
            if phase == "next_param" {
                assert_eq!(SQL_SUCCESS, unsafe {
                    crate::api::SQLPutData(h.stmt, (&mut value as *mut u8).cast(), 1)
                });
            }
            let raw = h.stmt as usize;
            std::thread::scope(|scope| {
                // Stop the worker after operation registration but before it
                // reads/modifies DAE state, so cancellation cannot miss the call.
                let state = stmt.inner.lock().unwrap();
                let worker = scope.spawn(move || unsafe {
                    if phase.ends_with("param") {
                        let mut token = std::ptr::null_mut();
                        crate::api::SQLParamData(raw as SqlHandle, &mut token)
                    } else {
                        let mut value = b'7';
                        crate::api::SQLPutData(
                            raw as SqlHandle,
                            (&mut value as *mut u8).cast(),
                            match phase {
                                "empty_put" => 0,
                                "null_put" => SQL_NULL_DATA,
                                _ => 1,
                            },
                        )
                    }
                });
                let deadline = Instant::now() + Duration::from_secs(2);
                while !stmt.cancellation_state_for_test().0 {
                    assert!(
                        Instant::now() < deadline,
                        "{phase}: operation did not start"
                    );
                    std::thread::yield_now();
                }
                let cancel =
                    scope.spawn(move || unsafe { crate::api::SQLCancel(raw as SqlHandle) });
                while !stmt.cancellation_state_for_test().1 {
                    assert!(Instant::now() < deadline, "{phase}: cancel did not signal");
                    std::thread::yield_now();
                }
                drop(state);
                assert_eq!(SQL_SUCCESS, cancel.join().unwrap());
                assert!(!stmt.inner.lock().unwrap().needs_data());
                assert_eq!(
                    stmt.inner.lock().unwrap().diag_records[0].sql_state,
                    *b"HY008"
                );
                assert_eq!(SQL_ERROR, worker.join().unwrap(), "{phase}");
            });
            let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
            });
            assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum CursorPhase {
        Fetch,
        ReadAhead,
        GetData,
        Plp,
        GetDataReadAhead,
        MoreResults,
        Close,
        EndTran,
        AutocommitOn,
        Idle,
        IdlePlp,
        IdleClose,
    }

    fn cancel_cursor_phase(phase: CursorPhase, acknowledge: bool, stall: bool) {
        cancel_cursor_phase_with(phase, acknowledge, stall, false);
    }

    /// `SQL_CA_SS_DATA_CLASSIFICATION` on `ird`: `SQL_SUCCESS` with a payload,
    /// `SQL_ERROR` (`HY091`) without one.
    fn ird_classification(ird: SqlHandle) -> SqlReturn {
        let mut buffer = [0u8; 256];
        let mut length = 0;
        unsafe {
            crate::api::get_desc_field::sql_get_desc_field_w(
                ird,
                0,
                i16::try_from(crate::api::odbc_types::SQL_CA_SS_DATA_CLASSIFICATION).unwrap(),
                buffer.as_mut_ptr().cast(),
                256,
                &mut length,
            )
        }
    }

    /// A cancellation discovered mid-`SQLFetch`, mid-`SQLGetData` or during
    /// the read-ahead after a row fails the call, so it drops the result
    /// set's classification with the cursor.
    #[test]
    fn a_cancelled_row_read_drops_the_classification() {
        for phase in [
            CursorPhase::Fetch,
            CursorPhase::ReadAhead,
            CursorPhase::GetData,
        ] {
            cancel_cursor_phase_with(phase, true, false, true);
        }
    }

    /// `classified` negotiates Data Classification and sends a
    /// DATACLASSIFICATION token with the result set, so the cancelled call
    /// must also drop the IRD's classification.
    fn cancel_cursor_phase_with(
        phase: CursorPhase,
        acknowledge: bool,
        stall: bool,
        classified: bool,
    ) {
        use crate::api::odbc_types::*;
        use crate::handles::stmt::STMT_STATE_CURSOR_OPEN;
        use mssql_mock_tds::protocol::{build_attention_ack_packet, build_query_result};
        use mssql_mock_tds::server::ConnectionProcessor;
        use mssql_mock_tds::{
            ColumnDefinition, ColumnValue, QueryRegistry, QueryResponse, Row, SqlDataType,
        };
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = stmt.parent_dbc();
        let server_runtime = tokio::runtime::Runtime::new().unwrap();
        let response = if matches!(
            phase,
            CursorPhase::Plp | CursorPhase::GetDataReadAhead | CursorPhase::IdlePlp
        ) {
            QueryResponse::new(
                vec![ColumnDefinition::new("", SqlDataType::VarBinaryMax)],
                vec![Row::new(vec![ColumnValue::VarBinaryMax(vec![vec![1; 32]])])],
            )
        } else if matches!(phase, CursorPhase::GetData) {
            QueryResponse::new(
                vec![
                    ColumnDefinition::new("", SqlDataType::Int),
                    ColumnDefinition::new("", SqlDataType::Int),
                ],
                vec![Row::new(vec![ColumnValue::Int(1), ColumnValue::Int(2)])],
            )
        } else {
            QueryResponse::select_one()
        };
        // One label, "L"/"1", on the first column, in the v1 layout.
        let classification: &[u8] = &[
            0xA3, 1, 0, 1, b'L', 0, 1, b'1', 0, 0, 0, 1, 0, 1, 0, 0, 0, 0xFF, 0xFF,
        ];
        let full = if classified {
            mssql_mock_tds::protocol::build_query_result_with_extras(&response, classification, &[])
        } else {
            build_query_result(&response)
        };
        // Hold back part of a value, a PLP read-ahead, or the final DONE.
        let held = match phase {
            CursorPhase::Fetch | CursorPhase::GetData => 13 + 5,
            CursorPhase::Plp => 13 + 4 + 32,
            _ => 13,
        };
        let split = full.len() - held;
        let mut prefix = full[..split].to_vec();
        prefix[1] = 0;
        prefix[2..4].copy_from_slice(&u16::try_from(split).unwrap().to_be_bytes());
        let mut tail = vec![4, 1, 0, 0, 0, 0, 2, 0];
        tail.extend_from_slice(&full[split..]);
        let tail_len = u16::try_from(tail.len()).unwrap();
        tail[2..4].copy_from_slice(&tail_len.to_be_bytes());
        let (attention_tx, attention_rx) = std::sync::mpsc::channel();
        let (settle_tx, settle_rx) = tokio::sync::oneshot::channel();
        let (tail_tx, tail_rx) = std::sync::mpsc::channel();
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let (addr, server) = server_runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(10), async move {
                    let (mut socket, peer) = listener.accept().await.unwrap();
                    let mut registry = QueryRegistry::new();
                    registry.register("SELECT 1", QueryResponse::select_one());
                    let mut processor = ConnectionProcessor::new(
                        0,
                        peer,
                        Arc::new(tokio::sync::Mutex::new(registry)),
                        None,
                    );
                    let mut first = true;
                    let mut settle_rx = Some(settle_rx);
                    let mut ack_rx = Some(ack_rx);
                    loop {
                        let mut header = [0u8; 8];
                        if let Err(error) = socket.read_exact(&mut header).await {
                            assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
                            break;
                        }
                        let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
                        let mut body = vec![0; len - 8];
                        socket.read_exact(&mut body).await.unwrap();
                        if header[0] == 0x12 {
                            socket
                                .write_all(
                                    &mssql_mock_tds::protocol::build_prelogin_response_with_fedauth(
                                        false, true,
                                    ),
                                )
                                .await
                                .unwrap();
                        } else if processor.is_authenticated() && header[0] == 1 && first {
                            first = false;
                            socket.write_all(&prefix).await.unwrap();
                        } else if header[0] == 6 {
                            attention_tx.send(()).unwrap();
                            settle_rx.take().unwrap().await.unwrap();
                            if !acknowledge {
                                if stall {
                                    tokio::time::sleep(Duration::from_secs(3)).await;
                                }
                                break;
                            }
                            socket.write_all(&tail).await.unwrap();
                            tail_tx.send(()).unwrap();
                            ack_rx.take().unwrap().await.unwrap();
                            socket
                                .write_all(&build_attention_ack_packet())
                                .await
                                .unwrap();
                        } else {
                            processor.buffer_mut().extend_from_slice(&header);
                            processor.buffer_mut().extend_from_slice(&body);
                            if let Some(reply) =
                                processor.process_packet(&mut socket).await.unwrap()
                            {
                                socket.write_all(&reply).await.unwrap();
                            }
                        }
                    }
                })
                .await
                .unwrap();
            });
            (addr, server)
        });
        let mut context = ClientContext::default();
        context.user_name = "sa".to_string();
        context.password = "unused-by-the-mock-server".to_string();
        context.database = "master".to_string();
        if classified {
            context.requested_data_classification_version =
                Some(mssql_tds::token::data_classification::DataClassificationVersion::Version1);
        }
        context.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };
        let client = dbc
            .runtime
            .block_on(TdsConnectionProvider {}.create_client(
                context,
                &format!("tcp:{},{}", addr.ip(), addr.port()),
                None,
            ))
            .unwrap();
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.install(client);
            state.connection_state = crate::handles::dbc::ConnectionState::Connected;
        }
        let connection_end_tran = matches!(phase, CursorPhase::EndTran);
        let connection_autocommit = matches!(phase, CursorPhase::AutocommitOn);
        let connection_close = connection_end_tran || connection_autocommit;
        if connection_close {
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLSetConnectAttrW(
                    h.dbc,
                    SQL_ATTR_AUTOCOMMIT,
                    SQL_AUTOCOMMIT_OFF as usize as SqlPointer,
                    0,
                )
            });
        }
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
        assert_eq!(
            SQL_SUCCESS,
            unsafe {
                crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
            },
            "{:?}",
            stmt.inner.lock().unwrap().diag_records
        );
        if connection_close {
            let state = dbc.inner.lock().unwrap();
            assert!(!state.autocommit);
            assert!(state.local_tran_started);
            assert!(state.wire.client().unwrap().has_active_transaction());
        }
        let mut bound = 0i32;
        let mut length = 0;
        if matches!(
            phase,
            CursorPhase::Fetch | CursorPhase::ReadAhead | CursorPhase::GetData
        ) {
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLBindCol(
                    h.stmt,
                    1,
                    SQL_C_LONG,
                    (&mut bound as *mut i32).cast(),
                    4,
                    &mut length,
                )
            });
        }
        if matches!(
            phase,
            CursorPhase::GetData
                | CursorPhase::Plp
                | CursorPhase::GetDataReadAhead
                | CursorPhase::IdlePlp
        ) {
            assert_eq!(
                SQL_SUCCESS,
                unsafe { crate::api::SQLFetch(h.stmt) },
                "{phase:?}"
            );
        }
        if matches!(phase, CursorPhase::IdlePlp) {
            let mut data = [0u8; 4];
            assert_eq!(SQL_SUCCESS_WITH_INFO, unsafe {
                crate::api::SQLGetData(
                    h.stmt,
                    1,
                    SQL_C_BINARY,
                    data.as_mut_ptr().cast(),
                    4,
                    &mut length,
                )
            });
        }
        let raw = h.stmt as usize;
        let raw_dbc = h.dbc as usize;
        if stall || connection_close {
            // Change after execution to verify the current connection attribute,
            // not the execute-time snapshot, controls cancellation settlement.
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLSetConnectAttrW(
                    h.dbc,
                    SQL_ATTR_CONNECTION_TIMEOUT,
                    1usize as SqlPointer,
                    0,
                )
            });
        }
        if classified {
            assert_eq!(ird_classification(h.ird()), SQL_SUCCESS, "{phase:?}");
        }
        std::thread::scope(|scope| {
            let idle = matches!(
                phase,
                CursorPhase::Idle | CursorPhase::IdlePlp | CursorPhase::IdleClose
            );
            // SQLCancel reports 01S05; the close it performs reports nothing extra.
            let idle_success = if matches!(phase, CursorPhase::IdleClose) {
                SQL_SUCCESS
            } else {
                SQL_SUCCESS_WITH_INFO
            };
            let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
            let idle_tx = cancel_tx.clone();
            let cancelled_at = Instant::now();
            let operation = scope.spawn(move || unsafe {
                let raw = raw as SqlHandle;
                match phase {
                    CursorPhase::Idle | CursorPhase::IdlePlp => {
                        let rc = crate::api::SQLCancel(raw);
                        idle_tx.send(rc).unwrap();
                        rc
                    }
                    CursorPhase::IdleClose => {
                        let rc = crate::api::SQLFreeStmt(raw, SQL_CLOSE);
                        idle_tx.send(rc).unwrap();
                        rc
                    }
                    CursorPhase::Fetch | CursorPhase::ReadAhead => crate::api::SQLFetch(raw),
                    CursorPhase::MoreResults => crate::api::SQLMoreResults(raw),
                    CursorPhase::Close => crate::api::SQLFreeStmt(raw, SQL_CLOSE),
                    CursorPhase::EndTran => {
                        let rc = crate::api::SQLEndTran(
                            SQL_HANDLE_DBC,
                            raw_dbc as SqlHandle,
                            SQL_COMMIT,
                        );
                        idle_tx.send(rc).unwrap();
                        rc
                    }
                    CursorPhase::AutocommitOn => {
                        let rc = crate::api::SQLSetConnectAttrW(
                            raw_dbc as SqlHandle,
                            SQL_ATTR_AUTOCOMMIT,
                            SQL_AUTOCOMMIT_ON as usize as SqlPointer,
                            0,
                        );
                        idle_tx.send(rc).unwrap();
                        rc
                    }
                    _ => {
                        let mut data = [0u8; 64];
                        let mut length = 0;
                        crate::api::SQLGetData(
                            raw,
                            if matches!(phase, CursorPhase::GetData) {
                                2
                            } else {
                                1
                            },
                            if matches!(phase, CursorPhase::GetData) {
                                SQL_C_LONG
                            } else {
                                SQL_C_BINARY
                            },
                            data.as_mut_ptr().cast(),
                            if matches!(phase, CursorPhase::GetDataReadAhead) {
                                64
                            } else {
                                4
                            },
                            &mut length,
                        )
                    }
                }
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while dbc.inner.lock().unwrap().wire.client().is_some() {
                assert!(
                    Instant::now() < deadline,
                    "{phase:?} did not enter network I/O"
                );
                std::thread::yield_now();
            }
            let cancel = (!idle && !connection_close).then(|| {
                scope.spawn(move || {
                    let rc = unsafe { crate::api::SQLCancel(raw as SqlHandle) };
                    cancel_tx.send(rc).unwrap();
                })
            });
            attention_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(cancel_rx.recv_timeout(Duration::from_millis(25)).is_err());
            settle_tx.send(()).unwrap();
            if acknowledge {
                tail_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                // An ordinary final DONE must not release the cancellation fence.
                assert!(cancel_rx.recv_timeout(Duration::from_millis(25)).is_err());
                ack_tx.send(()).unwrap();
            }
            assert_eq!(
                if connection_close {
                    if !acknowledge {
                        SQL_ERROR
                    } else if connection_autocommit {
                        SQL_SUCCESS_WITH_INFO
                    } else {
                        SQL_SUCCESS
                    }
                } else if idle {
                    if acknowledge { idle_success } else { SQL_ERROR }
                } else {
                    SQL_SUCCESS
                },
                cancel_rx.recv_timeout(Duration::from_secs(5)).unwrap()
            );
            if stall {
                assert!(cancelled_at.elapsed() >= Duration::from_secs(1));
                assert!(cancelled_at.elapsed() < Duration::from_secs(2));
            }
            // Do not join the operation before checking the cancellation fence.
            {
                let state = stmt.inner.lock().unwrap();
                assert!(!state.has_state(STMT_STATE_CURSOR_OPEN), "{phase:?}");
                assert!(state.active_plp.is_none());
                assert!(state.pending_fetch_error.is_none());
                if idle || connection_close {
                    if !acknowledge {
                        assert!(!state.diag_records.is_empty());
                        assert!(state.diag_records.iter().all(|d| d.sql_state != *b"01S05"));
                    } else if matches!(phase, CursorPhase::IdleClose) || connection_close {
                        assert!(state.diag_records.is_empty(), "{:?}", state.diag_records);
                    } else {
                        assert_eq!(state.diag_records.last().unwrap().sql_state, *b"01S05");
                    }
                } else if matches!(phase, CursorPhase::Close) {
                    // Close already abandons the response with its own ATTENTION,
                    // so SQLCancel waits for that settlement instead of interrupting it.
                    assert!(state.diag_records.is_empty(), "{:?}", state.diag_records);
                } else {
                    assert_eq!(state.diag_records[0].sql_state, *b"HY008");
                }
            }
            if classified {
                assert_eq!(ird_classification(h.ird()), SQL_ERROR, "{phase:?}");
            }
            {
                let state = dbc.inner.lock().unwrap();
                assert!(state.wire.owner().is_none());
                if connection_close {
                    if !acknowledge {
                        assert_eq!(state.diag_records[0].sql_state, *b"HY000");
                    } else if connection_autocommit {
                        assert_eq!(state.diag_records.len(), 1);
                        assert_eq!(state.diag_records[0].sql_state, *b"01000");
                    } else {
                        assert!(state.diag_records.is_empty(), "{:?}", state.diag_records);
                    }
                    assert_eq!(state.autocommit, connection_autocommit && acknowledge);
                    assert_eq!(state.local_tran_started, !acknowledge);
                    if acknowledge {
                        // SQLEndTran begins the next transaction; autocommit ON does not.
                        assert_eq!(
                            state.wire.client().unwrap().has_active_transaction(),
                            connection_end_tran
                        );
                    }
                }
                assert_eq!(
                    state.wire.client().unwrap().is_connection_dead(),
                    !acknowledge
                );
            }
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLFreeStmt(h.stmt, SQL_CLOSE)
            });
            assert_eq!(
                if idle && acknowledge {
                    idle_success
                } else if connection_autocommit && acknowledge {
                    SQL_SUCCESS_WITH_INFO
                } else if matches!(phase, CursorPhase::Close)
                    || (connection_end_tran && acknowledge)
                {
                    SQL_SUCCESS
                } else {
                    SQL_ERROR
                },
                operation.join().unwrap()
            );
            if let Some(cancel) = cancel {
                cancel.join().unwrap();
            }
        });
        if acknowledge {
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
            });
            assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        }
        // The server task is scoped to this mock, not a shared runtime.
        server.abort();
    }

    #[test]
    fn idle_cancel_sends_attention_and_waits_for_acknowledgement() {
        cancel_cursor_phase(CursorPhase::Idle, true, false);
        cancel_cursor_phase(CursorPhase::IdlePlp, true, false);
    }

    #[test]
    fn idle_cancel_bounds_missing_acknowledgement_and_retires_connection() {
        cancel_cursor_phase(CursorPhase::Idle, false, false);
        cancel_cursor_phase(CursorPhase::Idle, false, true);
    }

    /// msodbcsql's SQL_CLOSE cancels a response still arriving rather than
    /// draining it (`Cancel` → `ProcessTDSStream(TDS_TIMEOUT)`), bounded by the
    /// connection's cancellation timeout.
    #[test]
    fn free_stmt_close_abandons_a_pending_response_with_attention() {
        cancel_cursor_phase(CursorPhase::IdleClose, true, false);
        cancel_cursor_phase(CursorPhase::IdleClose, false, false);
        cancel_cursor_phase(CursorPhase::IdleClose, false, true);
    }

    #[test]
    fn cursor_cancellation_waits_for_ack_and_releases_all_cursor_state() {
        for phase in [
            CursorPhase::Fetch,
            CursorPhase::ReadAhead,
            CursorPhase::GetData,
            CursorPhase::Plp,
            CursorPhase::GetDataReadAhead,
            CursorPhase::MoreResults,
            CursorPhase::Close,
        ] {
            cancel_cursor_phase(phase, true, false);
        }
    }

    #[test]
    fn failed_cursor_cancellation_settlement_retires_connection() {
        cancel_cursor_phase(CursorPhase::Fetch, false, false);
    }

    #[test]
    fn connection_timeout_bounds_sql_cancel_and_retires_unacknowledged_connection() {
        cancel_cursor_phase(CursorPhase::Fetch, false, true);
    }

    #[test]
    fn connection_timeout_bounds_cursor_cleanup_before_end_tran() {
        cancel_cursor_phase(CursorPhase::EndTran, true, false);
        cancel_cursor_phase(CursorPhase::EndTran, false, true);
    }

    #[test]
    fn connection_timeout_bounds_cursor_cleanup_before_an_attribute_change() {
        cancel_cursor_phase(CursorPhase::AutocommitOn, true, false);
        cancel_cursor_phase(CursorPhase::AutocommitOn, false, true);
    }

    /// Replays a SQLCancel that signals after a call's last read but before
    /// the call returns, then finishes that call with `rc`.
    fn finish_after_late_cancel(stmt: &StmtHandle, raw: SqlHandle, rc: SqlReturn) -> SqlReturn {
        use std::time::{Duration, Instant};
        let operation = stmt.begin_operation().unwrap();
        let raw = raw as usize;
        std::thread::scope(|scope| {
            let cancel = scope.spawn(move || unsafe { crate::api::SQLCancel(raw as SqlHandle) });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !stmt.cancellation_state_for_test().1 {
                assert!(Instant::now() < deadline, "cancel did not signal");
                std::thread::yield_now();
            }
            let rc =
                super::super::exec_common::finish_operation(operation, stmt, raw as SqlHandle, rc);
            assert_eq!(SQL_SUCCESS, cancel.join().unwrap());
            rc
        })
    }

    #[test]
    fn late_cancellation_abandons_pending_rows_before_the_call_returns() {
        use crate::api::odbc_types::*;
        use crate::handles::stmt::STMT_STATE_CURSOR_OPEN;
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = stmt.parent_dbc();
        let rows = (1..=3)
            .map(|n| Row::new(vec![ColumnValue::Int(n)]))
            .collect();
        let _server = crate::test_support::connect_mock_server(
            dbc,
            "SELECT 1",
            QueryResponse::new(vec![ColumnDefinition::new("", SqlDataType::Int)], rows),
        );
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
        let exec = || unsafe {
            crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
        };
        assert_eq!(SQL_SUCCESS, exec());
        assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(h.stmt)
        );

        assert_eq!(
            SQL_ERROR,
            finish_after_late_cancel(stmt, h.stmt, SQL_SUCCESS)
        );
        {
            let state = stmt.inner.lock().unwrap();
            assert!(!state.has_state(STMT_STATE_CURSOR_OPEN));
            assert_eq!(state.diag_records.last().unwrap().sql_state, *b"HY008");
        }
        {
            let state = dbc.inner.lock().unwrap();
            assert!(state.wire.owner().is_none());
            assert!(!state.wire.client().unwrap().is_connection_dead());
        }
        // The settled signal must not reach the close or the next execution.
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLFreeStmt(h.stmt, SQL_CLOSE)
        });
        assert_eq!(SQL_SUCCESS, exec());
        for _ in 0..3 {
            assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        }
        assert_eq!(SQL_NO_DATA, unsafe { crate::api::SQLFetch(h.stmt) });
    }

    #[test]
    fn late_cancellation_after_the_response_completed_leaves_the_call_intact() {
        use crate::api::odbc_types::*;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = stmt.parent_dbc();
        let _server = crate::test_support::connect_mock_server(
            dbc,
            "SELECT 1",
            mssql_mock_tds::QueryResponse::select_one(),
        );
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
        });
        assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        assert!(dbc.inner.lock().unwrap().wire.owner().is_none());

        assert_eq!(
            SQL_SUCCESS,
            finish_after_late_cancel(stmt, h.stmt, SQL_SUCCESS)
        );
        assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
        assert_eq!(SQL_NO_DATA, unsafe { crate::api::SQLFetch(h.stmt) });
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLFreeStmt(h.stmt, SQL_CLOSE)
        });
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
        });
        assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLFreeStmt(h.stmt, SQL_CLOSE)
        });

        // A continued execution reuses the statement's handle without
        // replacing it; the settled signal must not have left it latched.
        assert_eq!(
            SQL_SUCCESS,
            finish_after_late_cancel(stmt, h.stmt, SQL_SUCCESS)
        );
        let continued = stmt.execution_cancel().unwrap();
        let mut client = dbc.inner.lock().unwrap().wire.take_lease_for_test(h.stmt);
        dbc.runtime.block_on(async {
            client
                .execute(
                    "SELECT 1".to_string(),
                    mssql_tds::connection::tds_client::ExecuteOptions::new().cancel(&continued),
                )
                .await
                .unwrap();
            client.close_query().await.unwrap();
        });
        assert!(dbc.return_lease(client, LeaseReturn::Release));
    }

    fn cancel_blocked(h: &TestHandles, execute: impl FnOnce(SqlHandle) -> SqlReturn + Send) {
        cancel_blocked_then(h, execute, || {});
    }

    /// Runs `execute` on a worker, cancels it once its request is in flight and
    /// checks it unwound with `HY008` and released a live connection.
    fn cancel_in_flight(h: &TestHandles, execute: impl FnOnce(SqlHandle) -> SqlReturn + Send) {
        use std::time::{Duration, Instant};
        let dbc = unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) };
        let raw = h.stmt as usize;
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let worker = scope.spawn(move || {
                tx.send(execute(raw as SqlHandle)).unwrap();
            });
            let started = Instant::now();
            while dbc.inner.lock().unwrap().wire.client().is_some()
                && started.elapsed() < Duration::from_secs(2)
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            // Let the request reach the mock's delayed-response read, rather
            // than testing only cancellation of a not-yet-sent request.
            std::thread::sleep(Duration::from_millis(200));
            let cancelled = Instant::now();
            assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLCancel(h.stmt) });
            let result = rx.recv_timeout(Duration::from_secs(5));
            worker.join().unwrap();
            assert_eq!(result.unwrap(), SQL_ERROR);
            assert!(cancelled.elapsed() < Duration::from_secs(5));
        });
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records[0].sql_state, *b"HY008");
            assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
            assert!(!state.needs_data());
        }
        {
            let state = dbc.inner.lock().unwrap();
            assert!(state.wire.owner().is_none());
            assert!(!state.wire.client().unwrap().is_connection_dead());
        }
    }

    /// An active cancel leaves no result, so the metadata readers answer as
    /// after a close: msodbcsql 18.6.2.1 reports `HY007` for an unprepared
    /// statement, measured without a Driver Manager.
    #[test]
    fn active_cancel_leaves_metadata_readers_without_a_result() {
        use crate::api::odbc_types::*;
        use mssql_mock_tds::QueryResponse;
        use std::time::Duration;

        for prepared in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) };
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let slow = "WAITFOR DELAY '00:00:08'; SELECT 2";
            let server = crate::test_support::connect_mock_server(
                dbc,
                slow,
                QueryResponse::select_one().with_delay(Duration::from_secs(8)),
            );
            server.register_query("SELECT 1", QueryResponse::select_one());
            let sql: Vec<u16> = slow.encode_utf16().collect();
            let sql_len = i32::try_from(sql.len()).unwrap();
            if prepared {
                assert_eq!(SQL_SUCCESS, unsafe {
                    crate::api::SQLPrepareW(h.stmt, sql.as_ptr(), sql_len)
                });
            }
            cancel_in_flight(&h, |raw| unsafe {
                if prepared {
                    crate::api::SQLExecute(raw)
                } else {
                    crate::api::SQLExecDirectW(raw, sql.as_ptr(), sql_len)
                }
            });
            let expected = if prepared { *b"HY010" } else { *b"HY007" };
            let mut columns = -1;
            assert_eq!(SQL_ERROR, unsafe {
                crate::api::SQLNumResultCols(h.stmt, &mut columns)
            });
            assert_eq!(columns, -1);
            assert_eq!(
                stmt.inner.lock().unwrap().diag_records[0].sql_state,
                expected,
                "prepared={prepared}"
            );
            let reuse: Vec<u16> = "SELECT 1".encode_utf16().collect();
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLExecDirectW(
                    h.stmt,
                    reuse.as_ptr(),
                    i32::try_from(reuse.len()).unwrap(),
                )
            });
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLNumResultCols(h.stmt, &mut columns)
            });
            assert_eq!(columns, 1);
        }
    }

    fn cancel_blocked_then(
        h: &TestHandles,
        execute: impl FnOnce(SqlHandle) -> SqlReturn + Send,
        before_reuse: impl FnOnce(),
    ) {
        cancel_in_flight(h, execute);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_eq!(SQL_SUCCESS_WITH_INFO, unsafe {
            crate::api::SQLCancel(h.stmt)
        });
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            *b"01S05"
        );
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLSetStmtAttrW(
                h.stmt,
                crate::api::odbc_types::SQL_ATTR_PARAMSET_SIZE,
                1usize as crate::api::odbc_types::SqlPointer,
                0,
            )
        });
        before_reuse();
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
        });
        assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        let mut value = 0i32;
        let mut len = 0;
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLGetData(
                h.stmt,
                1,
                crate::api::odbc_types::SQL_C_LONG,
                (&mut value as *mut i32).cast(),
                4,
                &mut len,
            )
        });
        assert_eq!(value, 1);
    }

    #[test]
    fn cancel_interrupts_statement_execute_paths_and_connection_is_reusable() {
        cancel_statement_phase("execute");
    }

    #[test]
    fn cancel_interrupts_implicit_transaction_startup_with_unlimited_query_timeout() {
        cancel_statement_phase("transaction");
    }

    #[test]
    fn cancel_interrupts_orphan_cleanup_with_unlimited_query_timeout() {
        cancel_statement_phase("unprepare");
    }

    fn cancel_statement_phase(phase: &str) {
        use crate::api::odbc_types::*;
        use mssql_mock_tds::QueryResponse;
        use std::time::Duration;

        for path in [
            "direct",
            "parameterized",
            "rpc",
            "prepared",
            "array",
            "type_info",
            "catalog",
            "describe_param",
            "streamed",
            "deferred",
        ] {
            if phase != "transaction" && matches!(path, "streamed" | "deferred")
                || phase == "unprepare" && path == "prepared"
            {
                continue;
            }
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) };
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let server = crate::test_support::connect_mock_server(
                dbc,
                "WAITFOR DELAY '00:00:08'; SELECT @P1",
                QueryResponse::select_one().with_delay(Duration::from_secs(8)),
            );
            server.register_query(
                "WAITFOR DELAY '00:00:08'; SELECT 2",
                QueryResponse::select_one().with_delay(Duration::from_secs(8)),
            );
            server.register_query("SELECT 1", QueryResponse::select_one());
            server.set_rpc_delay(Duration::from_secs(8));
            if phase == "transaction" {
                server.set_tm_begin_delay(Duration::from_secs(8));
                dbc.inner.lock().unwrap().autocommit = false;
            }
            dbc.set_connection_timeout(1);
            let sql: Vec<u16> = match path {
                "rpc" => "{call cancel_test}",
                "parameterized" | "array" => "WAITFOR DELAY '00:00:08'; SELECT ?",
                "describe_param" | "streamed" | "deferred" => "SELECT ?",
                _ => "WAITFOR DELAY '00:00:08'; SELECT 2",
            }
            .encode_utf16()
            .collect();
            let sql_len = i32::try_from(sql.len()).unwrap();
            let mut values = [7i32, 8];
            let mut indicator = SQL_DATA_AT_EXEC;
            if matches!(path, "streamed" | "deferred") {
                assert_eq!(SQL_SUCCESS, unsafe {
                    crate::api::SQLBindParameter(
                        h.stmt,
                        1,
                        SQL_PARAM_INPUT,
                        SQL_C_CHAR,
                        if path == "streamed" {
                            SQL_VARCHAR
                        } else {
                            SQL_INTEGER
                        },
                        10,
                        0,
                        values.as_mut_ptr().cast(),
                        4,
                        &mut indicator,
                    )
                });
            }
            if matches!(path, "parameterized" | "array") {
                assert_eq!(SQL_SUCCESS, unsafe {
                    crate::api::SQLBindParameter(
                        h.stmt,
                        1,
                        SQL_PARAM_INPUT,
                        SQL_C_LONG,
                        SQL_INTEGER,
                        10,
                        0,
                        values.as_mut_ptr().cast(),
                        4,
                        std::ptr::null_mut(),
                    )
                });
            }
            if path == "array" {
                assert_eq!(SQL_SUCCESS, unsafe {
                    crate::api::SQLSetStmtAttrW(
                        h.stmt,
                        SQL_ATTR_PARAMSET_SIZE,
                        2usize as SqlPointer,
                        0,
                    )
                });
            }
            if matches!(
                path,
                "prepared" | "array" | "describe_param" | "streamed" | "deferred"
            ) {
                assert_eq!(SQL_SUCCESS, unsafe {
                    crate::api::SQLPrepareW(h.stmt, sql.as_ptr(), sql_len)
                });
            }
            if phase == "unprepare" {
                crate::test_support::arm_pending_unprepare(dbc, stmt);
            }
            cancel_blocked_then(
                &h,
                move |raw| unsafe {
                    match path {
                        "prepared" | "array" | "streamed" | "deferred" => {
                            crate::api::SQLExecute(raw)
                        }
                        "type_info" => crate::api::SQLGetTypeInfoW(raw, SQL_ALL_TYPES),
                        "catalog" => crate::api::SQLTablesW(
                            raw,
                            std::ptr::null(),
                            0,
                            std::ptr::null(),
                            0,
                            std::ptr::null(),
                            0,
                            std::ptr::null(),
                            0,
                        ),
                        "describe_param" => crate::api::SQLDescribeParam(
                            raw,
                            1,
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                        ),
                        _ => crate::api::SQLExecDirectW(raw, sql.as_ptr(), sql_len),
                    }
                },
                || {
                    server.set_rpc_delay(Duration::ZERO);
                    server.set_tm_begin_delay(Duration::ZERO);
                },
            );
        }
    }

    #[test]
    fn cancel_interrupts_final_param_data_for_streamed_and_deferred_execution() {
        use crate::api::odbc_types::*;
        use mssql_mock_tds::QueryResponse;
        use std::time::Duration;

        for (buffered, prepared, mixed) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (true, false, true),
            (true, true, true),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) };
            let wire_sql = if mixed {
                "WAITFOR DELAY '00:00:08'; SELECT @P1, @P2"
            } else {
                "WAITFOR DELAY '00:00:08'; SELECT @P1"
            };
            let server = crate::test_support::connect_mock_server(
                dbc,
                wire_sql,
                QueryResponse::select_one().with_delay(Duration::from_secs(8)),
            );
            server.register_query("SELECT 1", QueryResponse::select_one());
            let mut indicator = SQL_DATA_AT_EXEC;
            let mut value = b'7';
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLBindParameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_CHAR,
                    if buffered { SQL_INTEGER } else { SQL_VARCHAR },
                    10,
                    0,
                    (&mut value as *mut u8).cast(),
                    1,
                    &mut indicator,
                )
            });
            let mut second_indicator = SQL_DATA_AT_EXEC;
            if mixed {
                assert_eq!(SQL_SUCCESS, unsafe {
                    crate::api::SQLBindParameter(
                        h.stmt,
                        2,
                        SQL_PARAM_INPUT,
                        SQL_C_CHAR,
                        SQL_VARCHAR,
                        10,
                        0,
                        (&mut value as *mut u8).cast(),
                        1,
                        &mut second_indicator,
                    )
                });
            }
            let sql: Vec<u16> = if mixed {
                "WAITFOR DELAY '00:00:08'; SELECT ?, ?"
            } else {
                "WAITFOR DELAY '00:00:08'; SELECT ?"
            }
            .encode_utf16()
            .collect();
            let sql_len = i32::try_from(sql.len()).unwrap();
            if prepared {
                assert_eq!(SQL_SUCCESS, unsafe {
                    crate::api::SQLPrepareW(h.stmt, sql.as_ptr(), sql_len)
                });
                assert_eq!(SQL_NEED_DATA, unsafe { crate::api::SQLExecute(h.stmt) });
            } else {
                assert_eq!(SQL_NEED_DATA, unsafe {
                    crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), sql_len)
                });
            }
            let mut token = std::ptr::null_mut();
            assert_eq!(SQL_NEED_DATA, unsafe {
                crate::api::SQLParamData(h.stmt, &mut token)
            });
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLPutData(h.stmt, (&mut value as *mut u8).cast(), 1)
            });
            if mixed {
                // Collecting the buffered value opens the deferred RPC; the
                // second parameter is then streamed without replacing its token.
                assert_eq!(SQL_NEED_DATA, unsafe {
                    crate::api::SQLParamData(h.stmt, &mut token)
                });
                assert_eq!(SQL_SUCCESS, unsafe {
                    crate::api::SQLPutData(h.stmt, (&mut value as *mut u8).cast(), 1)
                });
            }
            cancel_blocked(&h, |raw| unsafe {
                crate::api::SQLParamData(raw, &mut std::ptr::null_mut())
            });
        }
    }
}
