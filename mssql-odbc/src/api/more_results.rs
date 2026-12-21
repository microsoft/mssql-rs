// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLMoreResults.
//!
//! Mirrors msodbcsql's `SQLMoreResults`: close the current
//! rowset's reading state and advance to the next result set in the batch,
//! if any. Returns `SQL_SUCCESS` when a new result set is positioned,
//! `SQL_NO_DATA` when the batch is exhausted, or `SQL_ERROR` on failure.

use tracing::{debug, error};

use crate::api::exec_common::snapshot_bound_params;
use crate::api::output_params::write_back_output_params;

use mssql_tds::connection::tds_client::{ResultSet, StatementResult};

use super::close_cursor::reset_cursor_state;
use super::ird::{populate_ird, refresh_ended_batch_ird};
use crate::api::exec_common::{is_continued_statement_error, post_claim_error};
use crate::api::odbc_types::{
    SQL_ERROR, SQL_INVALID_HANDLE, SQL_NO_DATA, SQL_SUCCESS, SQL_SUCCESS_WITH_INFO, SqlHandle,
    SqlReturn,
};
use crate::api::sqlstate::{
    SQLSTATE_HY000, post_tds_error, post_tds_error_with_info, post_tds_info_messages,
};
use crate::error::free_errors;
use crate::error::post_sql_error;
use crate::handles::stmt::{STMT_STATE_CURSOR_OPEN, STMT_STATE_PREPARED, StmtState};
use crate::handles::wire::{ClaimPolicy, LeaseReturn, WireOwner};
use crate::handles::{HandleType, StmtHandle, handle_from_raw};

/// Advances to the next result set on a statement.
///
/// # Safety
/// `statement_handle` must be a valid `StmtHandle` or null.
pub(crate) unsafe fn sql_more_results(statement_handle: SqlHandle) -> SqlReturn {
    crate::ffi_entry!(
        "SQLMoreResults",
        statement_handle,
        debug!(?statement_handle, "SQLMoreResults called"),
        unsafe { sql_more_results_impl(statement_handle) }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`.
unsafe fn sql_more_results_impl(statement_handle: SqlHandle) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLMoreResults: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }
    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(stmt.object_type, HandleType::Stmt);
    sql_more_results_safe(statement_handle, stmt)
}

fn sql_more_results_safe(statement_handle: SqlHandle, stmt: &StmtHandle) -> SqlReturn {
    let operation = match stmt.begin_operation() {
        Ok(operation) => operation,
        Err(rc) => return rc,
    };
    let rc = sql_more_results_operation(statement_handle, stmt);
    super::exec_common::finish_operation(operation, stmt, statement_handle, rc)
}

fn sql_more_results_operation(statement_handle: SqlHandle, stmt: &StmtHandle) -> SqlReturn {
    let deferred_array_update = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLMoreResults: stmt mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut stmt_state);
        stmt_state.deferred_array_update.take()
    };
    // A buffered fetch deferred the current set's completion; msodbcsql reads
    // its DONE while discarding the rest of that result, posting its status
    // and diagnostics without failing the call (measured on 18.6.2.1).
    if deferred_array_update.is_some()
        && let Err(rc) =
            super::execute::publish_deferred_parameter_array(stmt, deferred_array_update)
    {
        return rc;
    }
    advance_results(statement_handle, stmt)
}

/// The body of `SQLMoreResults` after its diagnostics are cleared.
fn advance_results(statement_handle: SqlHandle, stmt: &StmtHandle) -> SqlReturn {
    // DESC locks must not nest beneath STMT, including the exhausted fast path.
    let snapshot = snapshot_bound_params(stmt);
    // Observe cursor state.
    let (cursor_open, bound_params) = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLMoreResults: stmt mutex poisoned");
            return SQL_ERROR;
        };
        // Unwrapped here, after the caller's `free_errors`, so both write-back
        // sites below get the params and header from one snapshot without a fallback.
        let Ok(bound_params) = snapshot else {
            post_sql_error(
                &mut stmt_state,
                SQLSTATE_HY000,
                0,
                "Internal error snapshotting output parameter bindings",
            );
            return SQL_ERROR;
        };
        if let Some(e) = stmt_state.pending_fetch_error.take() {
            // A prior fetch's read-ahead peek already discovered this result
            // set ends in a SQL Server error (see AB#47508's
            // release_busy_if_row_exhausted), but that call had already
            // committed to delivering its own row successfully, so the
            // diagnostic was deferred here instead of being lost under that
            // call's own success return.
            if !stmt_state.batch_exhausted {
                // Only that statement failed and the batch is still reserved,
                // so report it as the statement's result and let the next call
                // continue. msodbcsql returns SQL_NO_DATA here and leaves the
                // rest of the batch unread (docs/parity-deviations.md).
                let row_count = stmt_state.row_count;
                begin_error_result(&mut stmt_state, row_count);
                post_tds_error(&mut stmt_state, &e, SQLSTATE_HY000);
                drop(stmt_state);
                if populate_ird(stmt, &[], None).is_err()
                    && let Ok(mut stmt_state) = stmt.inner.lock()
                {
                    post_sql_error(
                        &mut stmt_state,
                        SQLSTATE_HY000,
                        0,
                        "Internal error refreshing result-set metadata",
                    );
                }
                return SQL_ERROR;
            }
            end_batch(&mut stmt_state);
            post_tds_error(&mut stmt_state, &e, SQLSTATE_HY000);
            drop(stmt_state);
            refresh_ird_after_batch_end(stmt);
            return SQL_ERROR;
        }
        if stmt_state.batch_exhausted && stmt_state.pending_row_counts.is_empty() {
            // A prior fetch's read-ahead peek already confirmed the wire has
            // nothing left anywhere in this batch — not just the current
            // result set, which is all `result_set_exhausted` would prove
            // (see AB#47508's release_busy_if_row_exhausted). The answer is
            // already known and needs no connection access at all: report it
            // even if a different statement has since claimed the
            // connection. A drained DML batch uses this path too, after its
            // application-visible counts have all been consumed.
            // Matches msodbcsql, whose SQLMoreResults has no busy
            // check of its own (`GetBatchCtxOrRecover` just falls through to
            // `SQL_NO_DATA_FOUND` once the batch context is gone).
            let output_rc = if let Some((values, status)) = stmt_state.pending_output_params.take()
            {
                // The values belong to this statement, not to the client that
                // may already be executing a different statement.
                unsafe {
                    write_back_output_params(
                        &mut stmt_state,
                        bound_params.params.as_slice(),
                        &bound_params.header,
                        &values,
                        status,
                    )
                }
            } else {
                SQL_SUCCESS
            };
            end_batch(&mut stmt_state);
            drop(stmt_state);
            let ird_rc = refresh_ird_after_batch_end(stmt);
            debug!("SQLMoreResults: batch already known exhausted; returning SQL_NO_DATA");
            return terminal_return(ird_rc, output_rc);
        }
        // A pure-DML batch queued one row count per statement; step through them
        // in memory (no cursor or connection) before falling back to the wire.
        if let Some(next) = stmt_state.pending_row_counts.pop_front() {
            // A queued count is still a result set, so the batch ordinal has to
            // advance with it: msodbcsql reports 1, 2, 3 across a pure-DML batch
            // exactly as it does across a batch of SELECTs.
            stmt_state.begin_result_set(Vec::new());
            stmt_state.row_count = next;
            debug!("SQLMoreResults: advanced to next DML result set");
            drop(stmt_state);
            if populate_ird(stmt, &[], None).is_err() {
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    post_sql_error(
                        &mut stmt_state,
                        SQLSTATE_HY000,
                        0,
                        "Internal error refreshing result-set metadata",
                    );
                }
                return SQL_ERROR;
            }
            return SQL_SUCCESS;
        }
        (stmt_state.has_state(STMT_STATE_CURSOR_OPEN), bound_params)
    };

    if !cursor_open {
        debug!("SQLMoreResults: no cursor open; no more result sets");
        return SQL_NO_DATA;
    }

    let dbc = stmt.parent_dbc();

    // Claiming also re-reserves a wire that AB#47508's early release left
    // unreserved, so concurrent statements see it busy throughout the advance.
    let mut client = {
        let Ok(mut dbc_state) = dbc.inner.lock() else {
            error!("SQLMoreResults: dbc mutex poisoned");
            return SQL_ERROR;
        };
        match dbc_state.wire.claim(
            WireOwner::Statement(statement_handle),
            ClaimPolicy::IdleOrOwn,
        ) {
            Ok(lease) => lease,
            Err(claim_error) => {
                error!(?claim_error, "SQLMoreResults: connection is not available");
                post_claim_error(dbc_state, stmt, claim_error);
                return SQL_ERROR;
            }
        }
    };

    let result = dbc.runtime.block_on(async {
        let result = client.advance().await?;
        let mut metadata = None;
        let mut data_classification = None;
        let mut settled = None;
        if matches!(result, StatementResult::Rows) {
            metadata = Some(client.get_metadata().clone());
            data_classification = super::data_classification::capture(&client);
            // msodbcsql's navigation reads an empty result set through its
            // DONE, reporting a parameter set's status and any error now rather
            // than on the next fetch (measured on 18.6.2.1), and the outputs a
            // final empty set's DONE brings (18.07.0001).
            if !client.peek_past_current_row().await? {
                settled = Some(client.complete_current_result().await?);
            }
        }
        Ok((result, metadata, data_classification, settled))
    });
    let quiet_set = client.quietly_discarded_parameter_set();
    let array_update = super::execute::take_parameter_array_update(stmt, &mut client)
        .map(|update| update.map(|update| update.quiet(quiet_set)));
    match result {
        Ok((StatementResult::Rows, metadata, data_classification, settled)) => {
            // Positioned on a new row-returning result set. Refresh metadata,
            // clear row state, keep CURSOR_OPEN, and keep the wire reserved
            // unless settling an empty final set ended the batch.
            let metadata = metadata.unwrap_or_default();
            let row_count = client.last_rows_affected();
            let info_messages = client.take_info_messages();
            let batch_done = settled == Some(true);
            let pending_output_params =
                batch_done.then(|| (client.get_return_values(), client.get_return_status()));
            let lease_return = if batch_done {
                LeaseReturn::Release
            } else {
                LeaseReturn::KeepReservation
            };
            if !dbc.return_lease(client, lease_return) {
                return SQL_ERROR;
            }
            let array_rc = match array_update {
                Ok(update) => super::execute::apply_parameter_array_update(stmt, update),
                Err(rc) => rc,
            };
            // An empty set reached by a navigation that reports a set failure
            // with no status array is an error result with no columns, as
            // msodbcsql presents it, whichever set failed.
            let error_result = settled.is_some() && array_rc == SQL_ERROR;
            let (metadata, data_classification) = if error_result {
                (Vec::new(), None)
            } else {
                (metadata, data_classification)
            };
            let ird_ok = populate_ird(stmt, &metadata, data_classification).is_ok();
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLMoreResults: stmt mutex poisoned advancing result set");
                return SQL_ERROR;
            };
            stmt_state.begin_result_set(metadata);
            stmt_state.reset_row_stream();
            stmt_state.error_result = error_result;
            stmt_state.result_set_exhausted = settled.is_some();
            stmt_state.batch_exhausted = batch_done;
            stmt_state.pending_output_params = pending_output_params;
            // Refresh the count for the newly-positioned result set (-1 for a SELECT).
            stmt_state.row_count = row_count;
            let has_server_info = post_tds_info_messages(&mut stmt_state, &info_messages);
            drop(stmt_state);
            if !ird_ok {
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    post_sql_error(
                        &mut stmt_state,
                        SQLSTATE_HY000,
                        0,
                        "Internal error refreshing result-set metadata",
                    );
                }
                return SQL_ERROR;
            }
            debug!("SQLMoreResults: advanced to next result set");
            // As on the execute that reaches an empty final row set.
            let output_rc = super::output_params::deliver_pending_output_params(stmt);
            if output_rc == SQL_ERROR {
                super::exec_common::present_failed_outputs(stmt);
                return SQL_ERROR;
            }
            if array_rc != SQL_SUCCESS {
                array_rc
            } else if has_server_info || output_rc != SQL_SUCCESS {
                SQL_SUCCESS_WITH_INFO
            } else {
                SQL_SUCCESS
            }
        }
        Ok((StatementResult::NoRows { .. }, _, _, _)) => {
            // Positioned on a no-row statement result (PRINT / low-severity
            // RAISERROR / DDL / DML): zero columns, so it is not fetchable
            // (SQLFetch returns 24000), but it is a navigable result and may
            // carry diagnostic messages. The connection stays busy so a further
            // SQLMoreResults can advance past it. Matches msodbcsql.
            let row_count = client.last_rows_affected();
            let info_messages = client.take_info_messages();
            if !dbc.return_lease(client, LeaseReturn::KeepReservation) {
                return SQL_ERROR;
            }
            let array_rc = match array_update {
                Ok(update) => super::execute::apply_parameter_array_update(stmt, update),
                Err(rc) => rc,
            };
            let ird_ok = populate_ird(stmt, &[], None).is_ok();
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLMoreResults: stmt mutex poisoned on no-row result");
                return SQL_ERROR;
            };
            stmt_state.begin_result_set(Vec::new());
            // Surface this no-row statement's own affected-row count for
            // SQLRowCount now that we are positioned on it.
            stmt_state.row_count = row_count;
            stmt_state.reset_row_stream();
            // A stale `true` here (inherited from a previous result set this
            // statement fetched to exhaustion) would make SQLFetch report
            // SQL_NO_DATA instead of the 24000 this zero-column result must
            // give — so this arm needs the same reset as the `Rows` arm even
            // though there is nothing to fetch on this result itself.
            stmt_state.result_set_exhausted = false;
            stmt_state.batch_exhausted = false;
            stmt_state.error_result = false;
            let has_server_info = post_tds_info_messages(&mut stmt_state, &info_messages);
            drop(stmt_state);
            if !ird_ok {
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    post_sql_error(
                        &mut stmt_state,
                        SQLSTATE_HY000,
                        0,
                        "Internal error refreshing result-set metadata",
                    );
                }
                return SQL_ERROR;
            }
            debug!("SQLMoreResults: advanced to a no-row statement result");
            if array_rc != SQL_SUCCESS {
                array_rc
            } else if has_server_info {
                SQL_SUCCESS_WITH_INFO
            } else {
                SQL_SUCCESS
            }
        }
        Ok((StatementResult::End, _, _, _)) => {
            // Batch exhausted. Close cursor state and release the connection.
            let info_messages = client.take_info_messages();
            let return_values = client.get_return_values();
            let return_status = client.get_return_status();
            if !dbc.return_lease(client, LeaseReturn::Release) {
                return SQL_ERROR;
            }
            let array_rc = match array_update {
                Ok(update) => super::execute::apply_parameter_array_update(stmt, update),
                Err(rc) => rc,
            };
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLMoreResults: stmt mutex poisoned at batch end");
                return SQL_ERROR;
            };
            end_batch(&mut stmt_state);
            post_tds_info_messages(&mut stmt_state, &info_messages);
            // ODBC makes output parameters and the return status readable only
            // once every result set the procedure produced has been consumed,
            // which is exactly here. Writing back earlier would let an
            // application read a value the spec says is not available yet.
            let output_rc = unsafe {
                write_back_output_params(
                    &mut stmt_state,
                    bound_params.params.as_slice(),
                    &bound_params.header,
                    &return_values,
                    return_status,
                )
            };
            drop(stmt_state);
            let ird_rc = refresh_ird_after_batch_end(stmt);
            debug!("SQLMoreResults: no more result sets");
            terminal_return(
                if ird_rc == SQL_ERROR {
                    SQL_ERROR
                } else {
                    array_rc
                },
                output_rc,
            )
        }
        Err(e) => {
            error!(%e, "SQLMoreResults: advance failed");
            // As in `fail_with_tds`: a failed last statement ends the batch.
            let continued = is_continued_statement_error(&client, &e);
            let completion = if continued {
                dbc.runtime.block_on(client.complete_failed_statement())
            } else {
                Ok(false)
            };
            let info_messages = client.take_info_messages();
            let row_count = client.last_rows_affected();
            if matches!(completion, Ok(true)) {
                let ird_ok = populate_ird(stmt, &[], None).is_ok();
                if !dbc.return_lease(client, LeaseReturn::KeepReservation) {
                    return SQL_ERROR;
                }
                let _array_rc = match array_update {
                    Ok(update) => super::execute::apply_parameter_array_update(stmt, update),
                    Err(rc) => rc,
                };
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    begin_error_result(&mut stmt_state, row_count);
                    post_tds_error_with_info(&mut stmt_state, &e, SQLSTATE_HY000, &info_messages);
                }
                if !ird_ok && let Ok(mut stmt_state) = stmt.inner.lock() {
                    post_sql_error(
                        &mut stmt_state,
                        SQLSTATE_HY000,
                        0,
                        "Internal error refreshing result-set metadata",
                    );
                }
                return SQL_ERROR;
            }
            if !dbc.return_lease(client, LeaseReturn::Release) {
                return SQL_ERROR;
            }
            let _array_rc = match array_update {
                Ok(update) => super::execute::apply_parameter_array_update(stmt, update),
                Err(rc) => rc,
            };
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                // Treat as terminal: clear cursor state and post diagnostic.
                end_batch(&mut stmt_state);
                if continued {
                    // The failed last statement is the current result, so the
                    // previous one's count no longer applies.
                    stmt_state.row_count = row_count;
                }
                post_tds_error_with_info(&mut stmt_state, &e, SQLSTATE_HY000, &info_messages);
                if let Err(completion_error) = &completion {
                    post_tds_error(&mut stmt_state, completion_error, SQLSTATE_HY000);
                }
            }
            refresh_ird_after_batch_end(stmt);
            SQL_ERROR
        }
    }
}

/// [`refresh_ended_batch_ird`], posting `HY000` when the IRD cannot be
/// rebuilt so the call fails rather than leaving the last result described.
fn refresh_ird_after_batch_end(stmt: &StmtHandle) -> SqlReturn {
    if refresh_ended_batch_ird(stmt).is_ok() {
        return SQL_SUCCESS;
    }
    if let Ok(mut stmt_state) = stmt.inner.lock() {
        post_sql_error(
            &mut stmt_state,
            SQLSTATE_HY000,
            0,
            "Internal error refreshing result-set metadata",
        );
    }
    SQL_ERROR
}

/// The return code of a `SQLMoreResults` call that found no further result.
///
/// A warning from the output write-back (`01004`, `01S07`) or from the last
/// parameter set (a failed set with a status array bound) stays posted but does
/// not replace `SQL_NO_DATA`: `SQL_SUCCESS_WITH_INFO` would tell the application
/// a result is positioned, so a caller looping on `SQL_SUCCEEDED` calls
/// `SQLNumResultCols` or `SQLFetch` on nothing. msodbcsql's
/// `ExportImp::SQLMoreResults` (`odbc/sqlcresl.cpp:350-358`) leaves early only
/// on `SQL_ERROR` from `ProcessTDSStream`, then sets `SQL_NO_DATA_FOUND` once
/// `RSType == RS_NONE`, keeping the posted records. Measured with
/// `SQL_DRIVER_VER` 18.07.0001 against SQL Server 17.00.4025: `SQL_NO_DATA`
/// with `01004` after a DML count, or with `42000` after a last parameter set
/// that failed without a result; `SQL_ERROR` with `22018`, or with `42000` when
/// no status array is bound. A row-returning procedure's outputs are reported
/// by the fetch, execute or `SQLMoreResults` that reads its return tokens
/// instead, and this call only sees them when nothing fetched to the end of the
/// final row set, or when a block cursor was requested at execute
/// (`outputs_await_more_results`).
fn terminal_return(array_rc: SqlReturn, output_rc: SqlReturn) -> SqlReturn {
    if array_rc == SQL_ERROR || output_rc == SQL_ERROR {
        SQL_ERROR
    } else {
        SQL_NO_DATA
    }
}

/// Closes the statement's cursor once `SQLMoreResults` ends its batch. A
/// prepared statement keeps describing its first row set to `SQLNumResultCols`,
/// `SQLColAttribute` and `SQLDescribeCol`, standing in for the description
/// msodbcsql keeps (`KEEP_PREPARED_INFO`, `sqlcresl.cpp:221-231`) and reads
/// back in `GetIRDField` (`sqlcdesc.cpp:6046-6055`): measured on 18.07.0001,
/// 1 column named `a` after `SELECT 1 AS a` then `SELECT 1 AS a, 2 AS b,
/// 3 AS c`, 2 after a DML count then `SELECT 8, 9`, and 0 without a row set.
/// Callers then rebuild the IRD from it (`refresh_ended_batch_ird`).
fn end_batch(stmt_state: &mut StmtState) {
    let description = stmt_state.has_state(STMT_STATE_PREPARED).then(|| {
        stmt_state
            .first_row_set
            .take()
            .unwrap_or_else(|| std::mem::take(&mut stmt_state.column_metadata))
    });
    reset_cursor_state(stmt_state);
    if description.is_some() {
        stmt_state.ended_batch_description = description;
    }
}

/// Positions on the result of a statement that failed while the rest of its
/// batch stays reserved: no columns and no cursor to fetch or close, as
/// msodbcsql presents it, and the next `SQLMoreResults` continues the batch.
fn begin_error_result(stmt_state: &mut StmtState, row_count: i64) {
    stmt_state.begin_result_set(Vec::new());
    stmt_state.reset_row_stream();
    stmt_state.row_count = row_count;
    stmt_state.result_set_exhausted = false;
    stmt_state.batch_exhausted = false;
    stmt_state.error_result = true;
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::ptr;

    use super::*;
    use crate::api::odbc_types::{SQL_NO_DATA, SQL_SUCCESS, SQL_SUCCESS_WITH_INFO};
    use crate::api::sqlstate::{ERR_NO_ACTIVE_TDS_CLIENT, SQLSTATE_08S01, SQLSTATE_HY000};
    use crate::handles::dbc::DbcHandle;
    use crate::test_support::TestHandles;
    use crate::test_support::assert_last_diag;
    use mssql_tds::error::Error as TdsError;
    use mssql_tds::test_client_support::{
        ScriptedToken, col_metadata_empty, done_more, done_no_more, info, tds_client_from_tokens,
    };

    /// Builds a scripted client, positions it on the batch's first statement,
    /// then injects it into `h`'s DBC as the busy client owning `h.stmt` with an
    /// open cursor — mirroring the state left by a successful `SQLExecDirect`.
    /// Returns the first statement's result so callers can assert on it.
    fn position_first_and_inject(h: &TestHandles, tokens: Vec<ScriptedToken>) -> StatementResult {
        position_first_and_inject_with_continue(h, tokens, false)
    }

    /// [`position_first_and_inject`] serving `rowsets[n]` as the integer rows of
    /// the nth COLMETADATA.
    fn position_first_and_inject_rows(
        h: &TestHandles,
        tokens: Vec<ScriptedToken>,
        rowsets: Vec<Vec<Vec<i32>>>,
    ) -> StatementResult {
        use mssql_tds::test_client_support::tds_client_from_tokens_with_int_rowsets;
        position_client(
            h,
            tds_client_from_tokens_with_int_rowsets(tokens, rowsets),
            false,
        )
    }

    fn position_first_and_inject_with_continue(
        h: &TestHandles,
        tokens: Vec<ScriptedToken>,
        continue_on_error: bool,
    ) -> StatementResult {
        position_client(h, tds_client_from_tokens(tokens), continue_on_error)
    }

    fn position_client(
        h: &TestHandles,
        mut client: mssql_tds::connection::tds_client::TdsClient,
        continue_on_error: bool,
    ) -> StatementResult {
        use mssql_tds::connection::tds_client::{BatchErrorMode, ExecuteOptions};

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let options = if continue_on_error {
            ExecuteOptions::new().on_error(BatchErrorMode::Continue)
        } else {
            ExecuteOptions::new()
        };
        let first = dbc
            .runtime
            .block_on(client.execute("SELECT 1;".to_string(), options))
            .unwrap();
        {
            let mut ss = stmt.inner.lock().unwrap();
            ss.set_state(STMT_STATE_CURSOR_OPEN);
        }
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
            ds.wire.set_owner_for_test(Some(h.stmt));
        }
        first
    }

    #[test]
    fn more_results_keeps_continuable_error_batch_open() {
        use mssql_tds::test_client_support::{col_metadata, int_columns, sql_error};

        let handles = TestHandles::with_env_dbc_stmt();
        let first = position_first_and_inject_with_continue(
            &handles,
            vec![
                col_metadata(int_columns(1)),
                done_more(),
                info(50000, 10, "before error"),
                sql_error(1222, 16, "Lock request time out period exceeded."),
                done_more(),
                col_metadata(int_columns(1)),
                done_no_more(),
            ],
            true,
        );
        assert_eq!(first, StatementResult::Rows);

        assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_ERROR);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        {
            let state = stmt.inner.lock().unwrap();
            assert!(state.has_state(STMT_STATE_CURSOR_OPEN));
            assert!(state.error_result);
            assert!(
                state
                    .diag_records
                    .iter()
                    .any(|record| record.native_error == 1222)
            );
            assert!(
                state
                    .diag_records
                    .iter()
                    .any(|record| record.message.contains("before error"))
            );
        }

        let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(handles.stmt)
        );
        assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_SUCCESS);
    }

    /// A failed last statement ends the batch once its completion is read,
    /// whether a plain DONE or an `EXEC`'s procedure tail: the connection is
    /// released and the statement can run again, as with msodbcsql.
    #[test]
    fn more_results_ends_the_batch_at_a_failed_last_statement() {
        use crate::api::exec_direct::sql_exec_direct_w;
        use crate::api::odbc_types::SqlInteger;
        use mssql_tds::test_client_support::{
            col_metadata, col_metadata_empty, done_in_proc_more, done_proc_no_more, int_columns,
            return_status, sql_error,
        };

        let completions = [
            vec![done_no_more()],
            vec![done_in_proc_more(), return_status(-6), done_proc_no_more()],
        ];
        for completion in completions {
            let handles = TestHandles::with_env_dbc_stmt();
            handles.mark_dbc_connected();
            let mut tokens = vec![
                col_metadata(int_columns(1)),
                done_more(),
                sql_error(50000, 16, "last statement failed"),
            ];
            tokens.extend(completion);
            tokens.extend([col_metadata_empty(), done_no_more()]);
            let first = position_first_and_inject_with_continue(&handles, tokens, true);
            assert_eq!(first, StatementResult::Rows);

            assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_ERROR);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            {
                let state = stmt.inner.lock().unwrap();
                assert!(!state.has_state(STMT_STATE_CURSOR_OPEN));
                assert!(state.diag_records.iter().any(|d| d.native_error == 50000));
            }
            let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
            assert_eq!(dbc.inner.lock().unwrap().wire.statement_owner(), None);

            let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
            assert_eq!(
                unsafe { sql_exec_direct_w(handles.stmt, sql.as_ptr(), sql.len() as SqlInteger) },
                SQL_SUCCESS
            );
        }
    }

    /// A failed statement whose completion cannot be read, here because the
    /// connection closes inside its procedure's tail, ends the batch: the
    /// statement's error and the read failure are both posted, and the
    /// connection is released.
    #[test]
    fn more_results_posts_a_failed_statement_completion_failure() {
        use mssql_tds::test_client_support::{
            col_metadata, done_in_proc_more, int_columns, sql_error,
        };

        let handles = TestHandles::with_env_dbc_stmt();
        let first = position_first_and_inject_with_continue(
            &handles,
            vec![
                col_metadata(int_columns(1)),
                done_more(),
                sql_error(50000, 16, "failed inside the procedure"),
                done_in_proc_more(),
            ],
            true,
        );
        assert_eq!(first, StatementResult::Rows);

        assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        {
            let state = stmt.inner.lock().unwrap();
            assert!(!state.has_state(STMT_STATE_CURSOR_OPEN));
            assert_eq!(state.diag_records.len(), 2);
            assert!(state.diag_records.iter().any(|d| d.native_error == 50000));
            assert!(
                state
                    .diag_records
                    .iter()
                    .any(|d| d.sql_state == SQLSTATE_08S01 && d.native_error == 0)
            );
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
        assert_eq!(dbc.inner.lock().unwrap().wire.statement_owner(), None);
    }

    /// A failed statement's result reports no affected-row count rather than
    /// the previous statement's, whether later statements follow or it ends the
    /// batch (msodbcsql 18.07.0001 reports -1 for both).
    #[test]
    fn a_failed_statement_result_reports_no_row_count() {
        use crate::api::exec_direct::sql_exec_direct_w;
        use crate::api::odbc_types::{SqlInteger, SqlLen};
        use crate::api::row_count::sql_row_count;
        use mssql_tds::test_client_support::{
            col_metadata, done_more_with_count, int_columns, sql_error,
            tds_client_from_tokens_with_int_rowsets,
        };

        let row_count = |h: &TestHandles| {
            let mut count: SqlLen = 0;
            assert_eq!(unsafe { sql_row_count(h.stmt, &mut count) }, SQL_SUCCESS);
            count
        };
        for later_result in [true, false] {
            let handles = TestHandles::with_env_dbc_stmt();
            handles.mark_dbc_connected();
            let mut tokens = vec![
                done_more_with_count(2),
                sql_error(50000, 16, "failed after the INSERT"),
            ];
            if later_result {
                tokens.extend([done_more(), col_metadata(int_columns(1)), done_no_more()]);
            } else {
                tokens.push(done_no_more());
            }
            let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
            dbc.inner.lock().unwrap().wire.put_client_for_test(
                tds_client_from_tokens_with_int_rowsets(tokens, vec![vec![vec![42]]]),
            );
            let sql: Vec<u16> = "INSERT t VALUES (1), (2); RAISERROR('e', 16, 1); SELECT 42"
                .encode_utf16()
                .collect();

            assert_eq!(
                unsafe { sql_exec_direct_w(handles.stmt, sql.as_ptr(), sql.len() as SqlInteger) },
                SQL_SUCCESS
            );
            assert_eq!(row_count(&handles), 2);
            // A count does not defer outputs; only a counted DONEINPROC ahead of
            // the return tokens or a block cursor does (msodbcsql 18.07.0001).
            assert!(
                !unsafe { handle_from_raw::<StmtHandle>(handles.stmt) }
                    .inner
                    .lock()
                    .unwrap()
                    .outputs_await_more_results
            );
            assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_ERROR);
            assert_eq!(row_count(&handles), -1, "later result: {later_result}");
            if later_result {
                assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_SUCCESS);
            }
            assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_NO_DATA);
        }
    }

    /// SQLMoreResults advances from one row set to the next, keeping the cursor
    /// open and the connection busy on the same statement while a row waits,
    /// and reports a truncated output from the call that reads the procedure's
    /// return tokens. The terminal call keeps `SQL_NO_DATA`, so a
    /// `SQL_SUCCEEDED` loop stops rather than calling `SQLNumResultCols` on no
    /// result, and the prepared statement then reports its first row set's width.
    #[test]
    fn more_results_advances_to_next_rowset_then_ends_the_batch() {
        use crate::api::bind_param::sql_bind_parameter;
        use crate::api::col_attribute::sql_col_attribute_w;
        use crate::api::describe_col::sql_describe_col_w;
        use crate::api::fetch::sql_fetch;
        use crate::api::num_result_cols::sql_num_result_cols;
        use crate::api::odbc_types::{
            SQL_C_CHAR, SQL_DESC_COUNT, SQL_INTEGER, SQL_PARAM_OUTPUT, SQL_VARCHAR,
        };
        use mssql_tds::datatypes::column_values::ColumnValues;
        use mssql_tds::datatypes::sql_string::{EncodingType, SqlString};
        use mssql_tds::query::result::ReturnValue;
        use mssql_tds::test_client_support::{
            col_metadata, done_in_proc_assignment, done_in_proc_more, done_proc_no_more,
            int_columns, return_value,
        };
        use mssql_tds::token::tokenitems::ReturnValueStatus;

        for (assignment, final_row) in [(false, true), (false, false), (true, true), (true, false)]
        {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut buffer = [0xffu8; 4];
            let mut length = -1;
            assert_eq!(
                unsafe {
                    sql_bind_parameter(
                        h.stmt,
                        1,
                        SQL_PARAM_OUTPUT,
                        SQL_C_CHAR,
                        SQL_VARCHAR,
                        8,
                        0,
                        buffer.as_mut_ptr().cast(),
                        4,
                        &raw mut length,
                    )
                },
                SQL_SUCCESS
            );
            let mut tokens = vec![
                col_metadata(int_columns(2)), // stmt1 row set
                done_more(),                  // terminates stmt1, more to come
                col_metadata(int_columns(3)), // stmt2 row set
                done_in_proc_more(),
            ];
            if assignment {
                tokens.push(done_in_proc_assignment());
            }
            tokens.extend([
                return_value(ReturnValue {
                    param_ordinal: 0,
                    param_name: "@P1".to_owned(),
                    value: ColumnValues::String(SqlString::new(
                        b"abcdefgh".to_vec(),
                        EncodingType::Utf8,
                    )),
                    column_metadata: Box::new(int_columns(1).remove(0)),
                    status: ReturnValueStatus::OutputParam,
                }),
                done_proc_no_more(),
            ]);
            let first = position_first_and_inject_rows(
                &h,
                tokens,
                vec![
                    vec![],
                    if final_row {
                        vec![vec![1, 2, 3]]
                    } else {
                        vec![]
                    },
                ],
            );
            assert_eq!(first, StatementResult::Rows);
            {
                let mut state = stmt.inner.lock().unwrap();
                state.set_state(STMT_STATE_PREPARED);
                state.begin_batch(int_columns(2));
            }

            // msodbcsql 18.07 reports the outputs on the call that reads the
            // return tokens: the fetch that ends a set with a row, or the
            // SQLMoreResults that reaches an empty final set. The terminal
            // SQLMoreResults is then clean. A counted DONEINPROC before the
            // return tokens (an assignment under NOCOUNT OFF) stops that read,
            // leaving the outputs to the terminal SQLMoreResults.
            let ret = unsafe { sql_more_results(h.stmt) };
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            assert_eq!(stmt.inner.lock().unwrap().column_metadata.len(), 3);
            if final_row {
                assert_eq!(ret, SQL_SUCCESS);
                assert_eq!(
                    dbc.inner.lock().unwrap().wire.statement_owner(),
                    Some(h.stmt)
                );
                assert_eq!(unsafe { sql_fetch(h.stmt) }, SQL_SUCCESS);
                assert_eq!(length, -1);
                assert_eq!(unsafe { sql_fetch(h.stmt) }, SQL_NO_DATA);
            } else {
                assert_eq!(
                    ret,
                    if assignment {
                        SQL_SUCCESS
                    } else {
                        SQL_SUCCESS_WITH_INFO
                    }
                );
                assert_eq!(
                    dbc.inner.lock().unwrap().wire.statement_owner(),
                    assignment.then_some(h.stmt)
                );
            }
            if assignment {
                if !final_row {
                    assert_eq!(unsafe { sql_fetch(h.stmt) }, SQL_NO_DATA);
                }
                assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
                assert_eq!(length, -1);
                assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
            }
            assert_eq!(&buffer, b"abc\0");
            assert_eq!(length, 8);
            {
                let state = stmt.inner.lock().unwrap();
                assert_eq!(state.diag_records.len(), 1);
                assert_eq!(state.diag_records[0].sql_state, *b"01004");
            }
            if !assignment {
                if !final_row {
                    assert_eq!(unsafe { sql_fetch(h.stmt) }, SQL_NO_DATA);
                    assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
                }
                assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
                assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
            }
            let mut columns = -1;
            assert_eq!(
                unsafe { sql_num_result_cols(h.stmt, &raw mut columns) },
                SQL_SUCCESS
            );
            assert_eq!(columns, 2);
            let mut count = -1;
            assert_eq!(
                unsafe {
                    sql_col_attribute_w(
                        h.stmt,
                        0,
                        SQL_DESC_COUNT,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &raw mut count,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(count, 2);
            let ird = unsafe { handle_from_raw::<crate::handles::DescHandle>(h.ird()) };
            assert_eq!(ird.inner.lock().unwrap().records.len(), 2);
            let mut data_type = 0;
            assert_eq!(
                unsafe {
                    sql_describe_col_w(
                        h.stmt,
                        2,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &raw mut data_type,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(data_type, SQL_INTEGER);
            assert_eq!(
                unsafe {
                    sql_describe_col_w(
                        h.stmt,
                        3,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &raw mut data_type,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                SQL_ERROR
            );
            assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
            assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
        }
    }

    #[test]
    fn more_results_surfaces_an_error_before_the_first_row() {
        use mssql_tds::test_client_support::{col_metadata, int_columns, sql_error};

        let handles = TestHandles::with_env_dbc_stmt();
        let first = position_first_and_inject(
            &handles,
            vec![
                col_metadata(int_columns(1)),
                done_more(),
                col_metadata(int_columns(1)),
                info(50000, 10, "before error"),
                sql_error(1222, 16, "Lock request time out period exceeded."),
                done_no_more(),
            ],
        );
        assert_eq!(first, StatementResult::Rows);

        assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_ERROR);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        {
            let state = stmt.inner.lock().unwrap();
            assert!(
                state
                    .diag_records
                    .iter()
                    .any(|record| record.native_error == 1222)
            );
            assert!(
                state
                    .diag_records
                    .iter()
                    .any(|record| record.message.contains("before error"))
            );
            assert!(!state.has_state(STMT_STATE_CURSOR_OPEN));
            assert!(state.pending_fetch_error.is_none());
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert!(state.wire.client().is_some());
        assert!(state.wire.statement_owner().is_none());
        drop(state);
        assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_NO_DATA);
        assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
    }

    #[test]
    fn more_results_reports_info_before_the_first_row() {
        use mssql_tds::test_client_support::{col_metadata, int_columns};

        let handles = TestHandles::with_env_dbc_stmt();
        position_first_and_inject(
            &handles,
            vec![
                col_metadata(int_columns(1)),
                done_more(),
                col_metadata(int_columns(1)),
                info(8153, 10, "Null value is eliminated by an aggregate."),
                done_no_more(),
            ],
        );

        assert_eq!(
            unsafe { sql_more_results(handles.stmt) },
            SQL_SUCCESS_WITH_INFO
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        assert!(
            stmt.inner
                .lock()
                .unwrap()
                .diag_records
                .iter()
                .any(|record| record.native_error == 8153)
        );
        assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_NO_DATA);
        assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
    }

    #[test]
    fn more_results_does_not_peek_beyond_an_empty_result() {
        use mssql_tds::test_client_support::{col_metadata, int_columns, sql_error};

        let handles = TestHandles::with_env_dbc_stmt();
        position_first_and_inject(
            &handles,
            vec![
                col_metadata(int_columns(1)),
                done_more(),
                col_metadata(int_columns(1)),
                done_more(),
                col_metadata(int_columns(1)),
                sql_error(1222, 16, "Lock request time out period exceeded."),
                done_no_more(),
            ],
        );

        assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_SUCCESS);
        assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_ERROR);
    }

    /// The first result set was fetched to exhaustion, which releases
    /// `active_stmt` early (AB#47508) *without* closing the cursor. Advancing
    /// past it with `SQLMoreResults` must (re-)claim `active_stmt` for this
    /// statement rather than assume it is already set — otherwise the freshly
    /// positioned second rowset is unreachable: the next `SQLFetch` hits
    /// `fill_rowset`'s "already drained" guard (which only checks
    /// `active_stmt`) and wrongly reports `SQL_NO_DATA` despite a real row
    /// waiting on the wire.
    #[test]
    fn more_results_reclaims_active_stmt_after_an_early_release() {
        use mssql_tds::test_client_support::{col_metadata, int_columns};

        let h = TestHandles::with_env_dbc_stmt();
        let first = position_first_and_inject_rows(
            &h,
            vec![
                col_metadata(int_columns(1)), // stmt1 row set
                done_more(),                  // terminates stmt1, more to come
                col_metadata(int_columns(1)), // stmt2 row set
                done_no_more(),
            ],
            vec![vec![], vec![vec![7]]],
        );
        assert_eq!(first, StatementResult::Rows);

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        // Simulate stmt1 having been fetched to exhaustion: active_stmt was
        // already released, but the cursor (and client) are still there.
        dbc.inner.lock().unwrap().wire.set_owner_for_test(None);

        let ret = unsafe { sql_more_results(h.stmt) };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(h.stmt),
            "must explicitly reclaim active_stmt, not just leave the released None"
        );
    }

    /// AB#49225: advancing an early-released statement while a
    /// connection-scoped operation holds the client is busy, not missing.
    #[test]
    fn more_results_reports_busy_while_a_connection_operation_holds_the_wire() {
        use crate::api::sqlstate::ERR_CONNECTION_BUSY;
        use crate::handles::wire::{ClaimPolicy, LeaseReturn, WireOwner};

        let h = TestHandles::with_env_dbc_stmt();
        position_first_and_inject(&h, vec![col_metadata_empty(), done_more()]);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let lease = {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.set_owner_for_test(None);
            ds.wire
                .claim(WireOwner::Connection, ClaimPolicy::IdleOnly)
                .unwrap()
        };

        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_CONNECTION_BUSY,
        );
        assert_eq!(
            dbc.inner.lock().unwrap().wire.owner(),
            Some(WireOwner::Connection)
        );
        dbc.return_lease(lease, LeaseReturn::Release);
    }

    /// A statement whose first result set was fetched to exhaustion (marked
    /// via a prior fetch's peek, AB#47508) must not have that stale flag leak
    /// into the next result set `SQLMoreResults` positions on — otherwise a
    /// perfectly fetchable second rowset would report `SQL_NO_DATA` on the
    /// very first `SQLFetch`.
    #[test]
    fn more_results_clears_a_stale_exhausted_flag_on_the_next_rowset() {
        use mssql_tds::test_client_support::{col_metadata, int_columns};

        let h = TestHandles::with_env_dbc_stmt();
        let first = position_first_and_inject_rows(
            &h,
            vec![
                col_metadata(int_columns(1)), // stmt1 row set
                done_more(),                  // terminates stmt1, more to come
                col_metadata(int_columns(1)), // stmt2 row set
                done_no_more(),
            ],
            vec![vec![], vec![vec![7]]],
        );
        assert_eq!(first, StatementResult::Rows);
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt.inner.lock().unwrap().result_set_exhausted = true;
        }

        let ret = unsafe { sql_more_results(h.stmt) };
        assert_eq!(ret, SQL_SUCCESS);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(!stmt.inner.lock().unwrap().result_set_exhausted);
    }

    /// SQLMoreResults surfaces a no-row statement result (message-bearing, zero
    /// columns) as SQL_SUCCESS_WITH_INFO with the cursor kept open, then reports
    /// SQL_NO_DATA and releases the connection when the batch is exhausted.
    #[test]
    fn more_results_surfaces_norow_then_end() {
        let h = TestHandles::with_env_dbc_stmt();
        let first = position_first_and_inject(
            &h,
            vec![
                col_metadata_empty(),        // stmt1 row set
                done_more(),                 // terminates stmt1
                info(50000, 10, "raise me"), // stmt2 message
                done_no_more(),              // stmt2 no-row result, last in batch
            ],
        );
        assert_eq!(first, StatementResult::Rows);

        // Advance onto the no-row statement result.
        let ret = unsafe { sql_more_results(h.stmt) };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(stmt.inner.lock().unwrap().column_metadata.is_empty());

        // Advance again: batch exhausted -> SQL_NO_DATA, cursor closed, released.
        let ret = unsafe { sql_more_results(h.stmt) };
        assert_eq!(ret, SQL_NO_DATA);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
    }

    #[test]
    fn more_results_errors_when_batch_end_ird_refresh_fails() {
        let h = TestHandles::with_env_dbc_stmt();
        let first = position_first_and_inject(
            &h,
            vec![
                col_metadata_empty(),
                done_more(),
                info(50000, 10, "raise me"),
                done_no_more(),
            ],
        );
        assert_eq!(first, StatementResult::Rows);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS_WITH_INFO);

        let ird = unsafe { handle_from_raw::<crate::handles::DescHandle>(h.ird()) };
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = ird.inner.lock().unwrap();
                panic!("poison the ird lock");
            }))
            .is_err()
        );

        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_ERROR);
        ird.inner.clear_poison();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY000);
    }

    /// Same re-claim requirement as
    /// `more_results_reclaims_active_stmt_after_an_early_release`, for the
    /// no-row-result arm: it also only "left `active_stmt` as is" before this
    /// fix, which broke the moment an earlier fetch had already released it.
    #[test]
    fn more_results_reclaims_active_stmt_advancing_to_a_norow_result() {
        let h = TestHandles::with_env_dbc_stmt();
        let first = position_first_and_inject(
            &h,
            vec![
                col_metadata_empty(),        // stmt1 row set
                done_more(),                 // terminates stmt1
                info(50000, 10, "raise me"), // stmt2 message
                done_no_more(),              // stmt2 no-row result, last in batch
            ],
        );
        assert_eq!(first, StatementResult::Rows);

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().wire.set_owner_for_test(None);

        let ret = unsafe { sql_more_results(h.stmt) };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(h.stmt),
            "must explicitly reclaim active_stmt for the still-navigable batch"
        );
    }

    /// A prior fetch's read-ahead peek can have discovered a trailing SQL
    /// Server error instead of a clean end of set (see AB#47508's
    /// `release_busy_if_row_exhausted`), deferred via `pending_fetch_error`
    /// since that fetch call had already committed to delivering its own row
    /// successfully. `SQLMoreResults` must drain and report it — not
    /// silently treat the closed batch as `SQL_NO_DATA` — even when called
    /// directly, with no intervening `SQLFetch` ever seeing it.
    #[test]
    fn more_results_surfaces_a_pending_fetch_error() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut ss = stmt.inner.lock().unwrap();
            ss.set_state(STMT_STATE_CURSOR_OPEN);
            ss.result_set_exhausted = true;
            ss.batch_exhausted = true;
            ss.pending_fetch_error = Some(TdsError::ProtocolError(
                "simulated trailing SQL Server error".to_string(),
            ));
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .set_owner_for_test(Some(h.stmt));

        let ret = unsafe { sql_more_results(h.stmt) };

        assert_eq!(ret, SQL_ERROR);
        let ss = stmt.inner.lock().unwrap();
        assert!(
            ss.diag_records
                .iter()
                .any(|d| d.message.contains("simulated trailing SQL Server error")),
            "the deferred error must be posted, not silently dropped as SQL_NO_DATA"
        );
        assert!(
            ss.pending_fetch_error.is_none(),
            "must be taken so it cannot leak into a later call"
        );
        assert!(!ss.has_state(STMT_STATE_CURSOR_OPEN));
    }

    /// **The blocking regression this tick fixes**, reproducing the
    /// reviewer's exact probe: statement A executes a single-statement,
    /// single-result-set batch, fetches its only row to exhaustion (which
    /// releases `active_stmt` early per AB#47508 and marks the whole batch
    /// — not just the current result set — as known-done), and statement B
    /// then claims the now-idle connection and executes its own query.
    /// `SQLMoreResults(A)` at that point must report `SQL_NO_DATA` without
    /// touching the connection at all — msodbcsql's `SQLMoreResults` has no
    /// busy check of its own — not `SQL_ERROR`/`HY000` from falling through
    /// to the ordinary busy-check path that only `SQLFetch` had a
    /// `result_set_exhausted` short-circuit for.
    #[test]
    fn more_results_fast_path_reports_no_data_when_batch_already_exhausted() {
        let mut h = TestHandles::with_env_dbc_stmt();
        let stmt_b = h.alloc_extra_stmt();
        let stmt_a = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut sa = stmt_a.inner.lock().unwrap();
            sa.set_state(STMT_STATE_CURSOR_OPEN);
            // As if A's own fetch already peeked past its lone row, found
            // the wire fully done (single-statement batch, no MORE), and
            // released the claim — exactly what release_busy_if_row_exhausted
            // does when `release` is true.
            sa.result_set_exhausted = true;
            sa.batch_exhausted = true;
        }

        // B has since claimed the connection and is actively using it.
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .set_owner_for_test(Some(stmt_b));
        // No client configured at all: if the fast path reached for the
        // connection this would fail with a different SQLSTATE (busy / no
        // active client) instead of SQL_NO_DATA.

        let ret = unsafe { sql_more_results(h.stmt) };

        assert_eq!(
            ret, SQL_NO_DATA,
            "must match msodbcsql, whose SQLMoreResults has no busy check at all"
        );
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(stmt_b),
            "B's claim on the connection must be left completely untouched"
        );
        assert!(
            !stmt_a
                .inner
                .lock()
                .unwrap()
                .has_state(STMT_STATE_CURSOR_OPEN)
        );
    }

    /// SQLMoreResults on an open cursor whose connection has no active client
    /// posts the no-active-client diagnostic and returns SQL_ERROR.
    #[test]
    fn more_results_no_active_client_errors() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut ss = stmt.inner.lock().unwrap();
            ss.set_state(STMT_STATE_CURSOR_OPEN);
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .set_owner_for_test(Some(h.stmt));

        let ret = unsafe { sql_more_results(h.stmt) };
        assert_eq!(ret, SQL_ERROR);
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_NO_ACTIVE_TDS_CLIENT,
        );
    }

    /// A transport failure while advancing (the drain hits a dead connection)
    /// surfaces as SQL_ERROR with a terminal cursor reset and the connection
    /// released.
    #[test]
    fn more_results_advance_failure_resets_and_errors() {
        let h = TestHandles::with_env_dbc_stmt();
        // Position on a row set, then leave nothing behind it so the drain hits
        // the end of the scripted stream and reports a closed connection.
        let first = position_first_and_inject(&h, vec![col_metadata_empty()]);
        assert_eq!(first, StatementResult::Rows);

        let ret = unsafe { sql_more_results(h.stmt) };
        assert_eq!(ret, SQL_ERROR);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            SQLSTATE_08S01
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        let rc = unsafe { sql_more_results(ptr::null_mut()) };
        assert_eq!(rc, SQL_INVALID_HANDLE);
    }

    #[test]
    fn no_cursor_and_no_pending_returns_no_data() {
        let h = TestHandles::with_env_dbc_stmt();
        let rc = unsafe { sql_more_results(h.stmt) };
        assert_eq!(rc, SQL_NO_DATA);
    }

    #[test]
    fn drained_dml_counts_defer_output_conversion_and_report_it_once() {
        use crate::api::bind_param::sql_bind_parameter;
        use crate::api::odbc_types::{SQL_C_CHAR, SQL_C_SLONG, SQL_PARAM_OUTPUT, SQL_VARCHAR};
        use mssql_tds::datatypes::column_values::ColumnValues;
        use mssql_tds::datatypes::sql_string::{EncodingType, SqlString};
        use mssql_tds::query::result::ReturnValue;
        use mssql_tds::test_client_support::int_columns;
        use mssql_tds::token::tokenitems::ReturnValueStatus;

        for (value, c_type, expected_rc, expected_state, expected_length) in [
            (ColumnValues::Int(73), SQL_C_SLONG, SQL_NO_DATA, None, 4),
            (
                ColumnValues::Float(12.75),
                SQL_C_SLONG,
                SQL_NO_DATA,
                Some(*b"01S07"),
                4,
            ),
            (
                ColumnValues::String(SqlString::new(b"abcdefgh".to_vec(), EncodingType::Utf8)),
                SQL_C_CHAR,
                SQL_NO_DATA,
                Some(*b"01004"),
                8,
            ),
            // msodbcsql zeroes the indicator before a conversion that fails.
            (
                ColumnValues::String(SqlString::new(b"invalid".to_vec(), EncodingType::Utf8)),
                SQL_C_SLONG,
                SQL_ERROR,
                Some(*b"22018"),
                0,
            ),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut buffer = [0u8; 4];
            let mut length = -1;
            assert_eq!(
                unsafe {
                    sql_bind_parameter(
                        h.stmt,
                        1,
                        SQL_PARAM_OUTPUT,
                        c_type,
                        SQL_VARCHAR,
                        8,
                        0,
                        buffer.as_mut_ptr().cast(),
                        4,
                        &raw mut length,
                    )
                },
                SQL_SUCCESS
            );
            {
                let mut state = stmt.inner.lock().unwrap();
                state.batch_exhausted = true;
                state.row_count = 2;
                state.pending_row_counts = VecDeque::from([1]);
                state.pending_output_params = Some((
                    vec![ReturnValue {
                        param_ordinal: 0,
                        param_name: "@P1".to_owned(),
                        value,
                        column_metadata: Box::new(int_columns(1).remove(0)),
                        status: ReturnValueStatus::OutputParam,
                    }],
                    None,
                ));
            }
            assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
            assert_eq!(buffer, [0; 4]);
            assert_eq!(length, -1);
            assert_eq!(stmt.inner.lock().unwrap().row_count, 1);
            assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
            assert_eq!(unsafe { sql_more_results(h.stmt) }, expected_rc);
            assert_eq!(length, expected_length);
            if expected_state.is_none() {
                assert_eq!(i32::from_ne_bytes(buffer), 73);
            }
            {
                let state = stmt.inner.lock().unwrap();
                assert_eq!(
                    state.diag_records.len(),
                    usize::from(expected_state.is_some())
                );
                if let Some(expected_state) = expected_state {
                    assert_eq!(state.diag_records[0].sql_state, expected_state);
                }
                assert!(state.pending_output_params.is_none());
            }
            buffer.fill(0xff);
            length = -2;
            assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
            assert_eq!(buffer, [0xff; 4]);
            assert_eq!(length, -2);
            assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
        }
    }

    #[test]
    fn pending_dml_counts_stepped_then_exhausted() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut s = stmt.inner.lock().unwrap();
            s.row_count = 3;
            s.pending_row_counts = VecDeque::from(vec![2, 1]);
        }

        // Each SQLMoreResults surfaces the next DML statement's count in memory.
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
        assert_eq!(stmt.inner.lock().unwrap().row_count, 2);

        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
        assert_eq!(stmt.inner.lock().unwrap().row_count, 1);

        // Queue drained and no cursor open -> end of batch.
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
    }

    /// A queued DML count is a result set as far as the batch ordinal is
    /// concerned. msodbcsql reports command 1, 2, 3 across a pure-DML batch
    /// exactly as it does across three SELECTs, so stepping the queue without
    /// advancing the ordinal would leave `SQL_SOPT_SS_CURRENT_COMMAND` stuck at
    /// 1 while `SQLMoreResults` walked the batch.
    #[test]
    fn stepping_pending_dml_counts_advances_the_command_ordinal() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut s = stmt.inner.lock().unwrap();
            s.begin_batch(Vec::new());
            s.pending_row_counts = VecDeque::from(vec![2, 1]);
        }
        assert_eq!(stmt.inner.lock().unwrap().current_command, 1);

        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
        assert_eq!(stmt.inner.lock().unwrap().current_command, 2);

        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
        assert_eq!(stmt.inner.lock().unwrap().current_command, 3);

        // End of batch holds the final ordinal rather than advancing past it.
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
        assert_eq!(stmt.inner.lock().unwrap().current_command, 3);
    }
}
