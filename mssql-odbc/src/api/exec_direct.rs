// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLExecDirectW — execute a SQL statement directly.

use tracing::{debug, error};

use std::time::Instant;

use mssql_tds::connection::tds_client::{BatchErrorMode, ExecuteOptions, StreamedParamStatus};

use super::escape::{CallSite, translate_for_execution};
use super::exec_common::{
    BoundParamSet, ParamsWithDae, build_named_params, build_positional_params, claim_connection,
    deduct_query_timeout, fail_with_tds, finish_execute_with_param_warning,
    flush_pending_unprepare, park_dae_client, park_deferred_dae, publish_scalar_processed,
    query_timeout_expired_error, snapshot_bound_params,
};
use super::sqlstate::*;
use super::txn::apply_statement_options;
use super::util::read_utf16_long;
use crate::api::odbc_types::{
    SQL_BIND_BY_COLUMN, SQL_ERROR, SQL_INVALID_HANDLE, SQL_NO_ROWCOUNT_TOTAL, SQL_NTS, SqlHandle,
    SqlInteger, SqlReturn, SqlWChar,
};
use crate::conversion::param_convert::{data_at_exec_indicator, is_output_direction};
use crate::error::free_errors;
use crate::error::post_sql_error;
use crate::handles::stmt::{
    STMT_STATE_CURSOR_OPEN, STMT_STATE_EXEC_CONTEXT, STMT_STATE_EXEC_STARTED, STMT_STATE_PREPARED,
};
use crate::handles::{HandleType, StmtHandle, handle_from_raw};

/// Implementation of `SQLExecDirectW`.
///
/// Executes a SQL statement directly on the connection associated with `statement_handle`.
/// `SQLFreeStmt(SQL_CLOSE)` to drain the wire and release the connection.
///
/// # Safety
/// - `statement_handle` must be a valid `StmtHandle` allocated by `SQLAllocHandle`.
/// - `statement_text` must point to a valid UTF-16 buffer readable for `text_length` characters.
///   If `text_length` is `SQL_NTS`, the string must be NUL-terminated.
/// - For each non-data-at-execution parameter, the currently bound value,
///   indicator, and octet-length buffers must remain readable according to the
///   bound C type and lengths. When `SQL_ATTR_PARAM_BIND_OFFSET_PTR` is
///   non-null, these readable extents begin at each bound base plus the
///   pointed-to signed byte offset, which may be negative, so every allocation
///   must cover that displaced range. The offset pointer itself must remain
///   readable for one `SqlLen`.
pub(crate) unsafe fn sql_exec_direct_w(
    statement_handle: SqlHandle,
    statement_text: *const SqlWChar,
    text_length: SqlInteger,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLExecDirectW",
        statement_handle,
        debug!(
            ?statement_handle,
            ?statement_text,
            text_length,
            "SQLExecDirectW called",
        ),
        unsafe { sql_exec_direct_w_impl(statement_handle, statement_text, text_length) }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`.
/// `statement_text` must be readable for `text_length` UTF-16 code units, or
/// through a NUL terminator when `text_length` is `SQL_NTS`.
/// For each non-data-at-execution parameter, the currently bound value,
/// indicator, and octet-length buffers must remain readable according to the
/// bound C type and lengths. When `SQL_ATTR_PARAM_BIND_OFFSET_PTR` is non-null,
/// these readable extents begin at each bound base plus the pointed-to signed
/// byte offset, which may be negative, so every allocation must cover that
/// displaced range. The offset pointer itself must remain readable for one
/// `SqlLen`.
unsafe fn sql_exec_direct_w_impl(
    statement_handle: SqlHandle,
    statement_text: *const SqlWChar,
    text_length: SqlInteger,
) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLExecDirectW: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(
        stmt.object_type,
        HandleType::Stmt,
        "SQLExecDirectW: handle is not a STMT"
    );

    // The DM rejects null statement_text before calling the driver; see SQLExecDirect spec.
    debug_assert!(
        !statement_text.is_null(),
        "SQLExecDirectW: statement_text is null — DM should have rejected this"
    );

    debug_assert!(
        text_length == SqlInteger::from(SQL_NTS) || text_length >= 0,
        "SQLExecDirectW: invalid text_length ({text_length}) — DM should have rejected this"
    );

    let sql = unsafe { read_utf16_long(statement_text, text_length) };
    sql_exec_direct_w_safe(statement_handle, stmt, sql)
}

fn sql_exec_direct_w_safe(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    sql: String,
) -> SqlReturn {
    debug!(sql = %sql, "SQLExecDirectW: executing");

    let operation = match stmt.begin_operation() {
        Ok(operation) => operation,
        Err(rc) => return rc,
    };
    let rc = sql_exec_direct_w_operation(statement_handle, stmt, sql);
    super::exec_common::finish_operation(operation, stmt, statement_handle, rc)
}

fn sql_exec_direct_w_operation(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    sql: String,
) -> SqlReturn {
    let dbc = stmt.parent_dbc();

    // The `EXEC_STARTED` claim must be taken before the APD is read and held
    // across the staging closure: staging reads the parameter-set size under the
    // DESC lock but the bind offset under the later STMT lock, and the crate
    // forbids holding both at once, so only the claim keeps the pair consistent.
    // A concurrent `SQLSetStmtAttrW` raising `SQL_ATTR_PARAMSET_SIZE` past 1
    // between the reads would let the stale size of 1 skip the `HYC00` refusal
    // below while the new offset shifts the one set that does run. Same
    // two-phase shape as `execute.rs`'s `stage_execution`.
    let cancel_handle = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLExecDirectW: stmt mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut stmt_state);
        // A statement awaiting data-at-execution input is in the ODBC "Need
        // Data" state, where anything but SQLPutData/SQLParamData/SQLCancel is
        // a sequence error rather than the cursor error a merely-busy
        // statement gets.
        if stmt_state.needs_data() {
            error!("SQLExecDirectW: statement is awaiting data-at-execution input");
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return SQL_ERROR;
        }
        if stmt_state.has_state(STMT_STATE_EXEC_STARTED | STMT_STATE_CURSOR_OPEN) {
            error!("SQLExecDirectW: statement has an active execute or open cursor");
            post_diag(&mut stmt_state, ERR_INVALID_CURSOR_STATE);
            return SQL_ERROR;
        }
        if let Err(rc) =
            super::exec_common::validate_parameter_focus(&mut stmt_state, "SQLExecDirectW")
        {
            return rc;
        }
        let cancel_handle = match stmt.new_execution_cancel() {
            Ok(handle) => handle,
            Err(rc) => return rc,
        };
        stmt_state.set_state(STMT_STATE_EXEC_STARTED);
        mssql_tds::trace_context::activate_execution();
        cancel_handle
    };

    // Check STMT state, gather parameter values, and reset prior context.
    let staged =
        (|| -> Result<(ParamsWithDae, String, usize, Option<CallSite>, u32), SqlReturn> {
            // Snapshotted before the STMT lock below is taken — this crate
            // never holds a STMT lock while acquiring a DESC lock (see
            // bind_col.rs's rationale). Inside the closure so its failure
            // funnels through the single release point below; nothing else
            // clears `STMT_STATE_EXEC_STARTED`, so a leak here bricks the
            // handle. Not applied to `stmt_state.bound_params` until the
            // early-return checks below have passed, so a rejected re-entry
            // during an active DAE sequence can't clobber that sequence's own
            // snapshot.
            let Ok(BoundParamSet {
                params: bound_params,
                header,
            }) = snapshot_bound_params(stmt)
            else {
                error!("SQLExecDirectW: failed to snapshot parameter bindings");
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    // The claim block above already cleared the diagnostics,
                    // and nothing between there and here posts one, so this
                    // `HY000` is record 1 without clearing again.
                    post_sql_error(
                        &mut stmt_state,
                        SQLSTATE_HY000,
                        0,
                        "Internal error reading parameter bindings",
                    );
                }
                return Err(SQL_ERROR);
            };

            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLExecDirectW: stmt mutex poisoned");
                return Err(SQL_ERROR);
            };
            stmt_state.bound_params = bound_params;
            // Translate escapes and rewrite markers, then read the bound parameter
            // buffers, all before mutating any state — so a malformed escape
            // (42000 / 22018 / 22001) or a binding error (07002 / HYC00) leaves the
            // statement unchanged and nothing reaches the wire.
            let output_flags: Vec<bool> = stmt_state
                .bound_params
                .iter()
                .map(|param| {
                    param
                        .as_ref()
                        .is_some_and(|param| is_output_direction(param.param.input_output_type))
                })
                .collect();
            let (rewritten_sql, marker_count, mut call) =
                match translate_for_execution(&sql, stmt_state.inert_attrs.noscan(), &output_flags)
                {
                    Ok(parts) => parts,
                    Err(e) => {
                        error!(error = %e, "SQLExecDirectW: escape translation failed");
                        post_sql_error(&mut stmt_state, e.state(), 0, e.message());
                        return Err(SQL_ERROR);
                    }
                };
            // msodbcsql batches one sp_executesql per set here (sqlccmd.cpp:3310).
            // Refused until AB#47939 wires that up: no shipped consumer drives it -
            // mssql-python's executemany always uses the prepare + execute path
            // (ddbc_bindings.cpp:3052). Refused with no markers too: msodbcsql sets
            // iRowEnd = dwArraySize regardless of parameter count
            // (sqlccmd.cpp:3192-3199), so running once instead of N times would
            // drop N-1 executions with nothing to show for it.
            if header.array_size > 1 {
                error!("SQLExecDirectW: parameter arrays are not supported on this path");
                post_sql_error(
                    &mut stmt_state,
                    SQLSTATE_HYC00,
                    0,
                    "Parameter arrays are not supported with SQLExecDirect; \
                     prepare the statement and use SQLExecute",
                );
                return Err(SQL_ERROR);
            }
            publish_scalar_processed(&header);
            let bind_offset = unsafe { header.bind_offset() };
            let mut has_dae = false;
            for index in 0..marker_count {
                let Some(Some(bound)) = stmt_state.bound_params.get(index) else {
                    post_diag(&mut stmt_state, ERR_UNBOUND_PARAMETER);
                    return Err(SQL_ERROR);
                };
                if index == 0
                    && call.as_ref().is_some_and(|c| c.returns_status)
                    && !is_output_direction(bound.param.input_output_type)
                {
                    post_diag(&mut stmt_state, ERR_INVALID_PARAMETER_TYPE);
                    return Err(SQL_ERROR);
                }
                let Ok(positioned) = bound.param.for_row(0, bind_offset, SQL_BIND_BY_COLUMN) else {
                    post_diag(&mut stmt_state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
                    return Err(SQL_ERROR);
                };
                has_dae |= unsafe { data_at_exec_indicator(&positioned) }.is_some();
                if positioned.sql_type == crate::api::odbc_types::SQL_SS_TABLE
                    && !has_dae
                    && call.as_ref().is_some_and(CallSite::is_rpc_eligible)
                {
                    let ordinal = index + 1;
                    let layout = stmt_state
                        .tvp_column_layouts
                        .get(&ordinal)
                        .copied()
                        .unwrap_or_default();
                    let columns = stmt_state
                        .tvp_column_bindings
                        .get(&ordinal)
                        .map_or(&[][..], Vec::as_slice);
                    let column_offset = if layout.bind_offset_ptr.is_null() {
                        0
                    } else {
                        unsafe {
                            layout
                                .bind_offset_ptr
                                .cast::<crate::api::odbc_types::SqlLen>()
                                .read_unaligned()
                        }
                    };
                    let mut tvp = positioned;
                    if stmt_state.tvp_column_layouts.contains_key(&ordinal) {
                        tvp.column_size = layout.array_size;
                    }
                    has_dae = unsafe {
                        super::exec_common::tvp_dae_cell_rows(
                            &tvp,
                            columns,
                            column_offset,
                            layout.bind_type,
                        )
                    }
                    .map_err(|source| {
                        let error = super::exec_common::ParamRowBuildError::Conversion {
                            parameter: ordinal,
                            source,
                        };
                        super::exec_common::post_param_row_build_error(&mut stmt_state, &error, 0);
                        SQL_ERROR
                    })?
                    .is_some();
                }
            }
            // Both streaming implementations execute text, so they need every named
            // variable, including a return assignment, rather than RPC arguments.
            call = call.filter(|c| c.is_rpc_eligible() && !has_dae);
            // A canonical call binds its parameters by position; everything else
            // binds them by the `@P1..@Pn` names the rewritten text declares.
            let rpc_call = call.as_ref();
            let named_params = match rpc_call {
                Some(c) => {
                    let skip = usize::from(c.returns_status);
                    unsafe {
                        build_positional_params(
                            &mut stmt_state,
                            marker_count,
                            skip,
                            bind_offset,
                            "SQLExecDirectW",
                        )
                    }?
                }
                None => unsafe {
                    build_named_params(&mut stmt_state, marker_count, bind_offset, "SQLExecDirectW")
                }?,
            };
            // A new execute invalidates prior metadata/context immediately, so a
            // later execute failure cannot expose stale SQLNumResultCols/DescribeCol state.
            stmt_state.clear_state(STMT_STATE_EXEC_CONTEXT);
            stmt_state.clear_result_metadata();
            stmt_state.reset_row_stream();
            stmt_state.row_count = SQL_NO_ROWCOUNT_TOTAL;
            stmt_state.pending_row_counts.clear();
            // Superseding a prepared plan orphans its server handle; release it
            // (deferred) once we hold the client below.
            stmt_state.orphan_prepared_handle();
            stmt_state.prepared = None;
            stmt_state.direct_marker_count = Some(marker_count);
            stmt_state.parameter_metadata.clear();
            stmt_state.parameter_udt_names.clear();
            stmt_state.clear_state(STMT_STATE_PREPARED);
            stmt_state.call_returns_status = call.as_ref().is_some_and(|c| c.returns_status);
            stmt_state.set_state(STMT_STATE_EXEC_STARTED);
            Ok((
                named_params,
                rewritten_sql,
                marker_count,
                call,
                stmt_state.query_timeout,
            ))
        })();
    let (named_params, rewritten_sql, marker_count, call, query_timeout) = match staged {
        Ok(staged) => staged,
        Err(rc) => {
            // Released at one point rather than at each of the staging block's
            // early returns: a statement left claimed would refuse its own
            // parameter setters and every later execute.
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
            }
            return rc;
        }
    };

    let ParamsWithDae {
        params,
        dae_params,
        tvp_row_counts,
        fractional_truncated,
    } = named_params;

    let budget = query_timeout;
    let started = Instant::now();
    let (mut client, query_timeout) = match claim_connection(
        dbc,
        stmt,
        statement_handle,
        "SQLExecDirectW",
        budget,
        started,
        &cancel_handle,
    ) {
        Ok(claimed) => claimed,
        Err(rc) => return rc,
    };

    // Release any handle orphaned by the reset above before running the batch.
    if let Err(e) = flush_pending_unprepare(
        dbc,
        stmt,
        &mut client,
        "SQLExecDirectW",
        query_timeout,
        &cancel_handle,
    ) {
        return fail_with_tds(dbc, stmt, statement_handle, client, &e);
    }

    // `query_timeout` (SQL_ATTR_QUERY_TIMEOUT) bounds every wire operation this
    // call makes, not just the final execute — matching msodbcsql's
    // `DropPrepHandle` / `CheckOptions`, which charge the same deducted budget
    // to the deferred `sp_unprepare` and the implicit transaction begin. Each
    // step's remaining allowance is `budget` minus the *cumulative* elapsed
    // time since this call began (`started` is fixed, never re-seeded), so
    // every step's cost is charged exactly once against the original budget,
    // and sub-second remainders accumulate across steps instead of each being
    // floored away independently — matching msodbcsql's own millisecond-
    // granularity deduction (`dwQueryTimeoutInMS` in `DropPrepHandle`). An
    // already-exhausted budget fails immediately with HYT00 rather than
    // sending the next step unbounded.
    if let Err(e) = apply_statement_options(
        dbc,
        stmt,
        &mut client,
        "SQLExecDirectW",
        budget,
        started,
        &cancel_handle,
    ) {
        return fail_with_tds(dbc, stmt, statement_handle, client, &e);
    }

    let query_timeout = match deduct_query_timeout(budget, started.elapsed()) {
        Ok(remaining) => remaining,
        Err(()) => {
            return fail_with_tds(
                dbc,
                stmt,
                statement_handle,
                client,
                &query_timeout_expired_error(),
            );
        }
    };

    // Data-at-execution parameters park the half-written RPC on the statement
    // and hand control to SQLParamData / SQLPutData. There is no prepared plan
    // to restore afterwards, so `None` is passed for it.
    if !dae_params.is_empty() {
        // A buffered parameter cannot be declared until its bytes are all in,
        // so no RPC is opened: the sequence collects its values and runs
        // `sp_executesql` from the last `SQLParamData` (AB#47590).
        if dae_params.iter().any(|param| param.is_buffered())
            && !super::exec_common::can_stream_before_buffered(&dae_params)
        {
            return park_deferred_dae(
                stmt,
                client,
                None,
                None,
                dae_params,
                tvp_row_counts,
                params,
                Some(rewritten_sql),
                query_timeout,
                fractional_truncated,
                "SQLExecDirectW",
            );
        }
        let begin_result = dbc.runtime.block_on(
            client.begin_sp_executesql(
                rewritten_sql,
                params,
                ExecuteOptions::new()
                    .timeout_secs(query_timeout)
                    .cancel(&cancel_handle),
            ),
        );
        return match begin_result {
            // Defensive: staging only reports DAE parameters when at least one
            // placeholder is present, so the TDS layer should not complete here.
            Ok(StreamedParamStatus::Complete(_)) => {
                error!(
                    dae_param_count = dae_params.len(),
                    "SQLExecDirectW: begin_sp_executesql completed despite data-at-execution parameters"
                );
                finish_execute_with_param_warning(
                    dbc,
                    stmt,
                    statement_handle,
                    client,
                    "SQLExecDirectW",
                    fractional_truncated,
                )
            }
            Ok(StreamedParamStatus::NeedData { .. }) => park_dae_client(
                stmt,
                client,
                None,
                None,
                dae_params,
                tvp_row_counts,
                fractional_truncated,
                "SQLExecDirectW",
            ),
            Err(e) => {
                error!(%e, "SQLExecDirectW: begin_sp_executesql failed");
                fail_with_tds(dbc, stmt, statement_handle, client, &e)
            }
        };
    }

    // Parameterized text runs via sp_executesql (direct execution, no cached
    // handle); unparameterized text runs as a plain SQL batch. Neither DBC nor
    // STMT lock is held during I/O. `query_timeout` (already deducted above)
    // bounds either call; `0` means unlimited, matching the ODBC default.
    let pending = super::ird::clear_for_send(stmt, &client);
    let exec_result: Result<(), mssql_tds::error::Error> = if let Some(call) = call.as_ref() {
        // A statement that is nothing but `{call proc(?)}` goes out as a TDS
        // RPC rather than as text, which is what makes output parameters and
        // the return status available. Anything less strict — a call inside a
        // batch, or with a literal argument — took the EXEC text form during
        // translation and runs through sp_executesql below.
        dbc.runtime
            .block_on(
                client.execute_stored_procedure(
                    call.proc_name.clone(),
                    Some(params),
                    None,
                    ExecuteOptions::new()
                        .timeout_secs(query_timeout)
                        .cancel(&cancel_handle),
                ),
            )
            .map(|_| ())
    } else if marker_count > 0 {
        dbc.runtime
            .block_on(
                client.execute_sp_executesql(
                    rewritten_sql,
                    params,
                    ExecuteOptions::new()
                        .timeout_secs(query_timeout)
                        .cancel(&cancel_handle),
                ),
            )
            .map(|_| ())
    } else {
        // Statement-wise navigation: position on the batch's first statement
        // (msodbcsql parity) so no-row statements (PRINT / RAISERROR / DML) are
        // individually navigable via SQLMoreResults. finish_execute inspects the
        // resulting client state. The *translated* text is sent: a statement
        // with no parameter markers can still carry escapes.
        dbc.runtime
            .block_on(
                client.execute(
                    rewritten_sql,
                    ExecuteOptions::new()
                        .timeout_secs(query_timeout)
                        .on_error(BatchErrorMode::Continue)
                        .cancel(&cancel_handle),
                ),
            )
            .map(|_| ())
    };
    if let Err(e) = exec_result {
        error!(%e, "SQLExecDirectW: execution failed");
        pending.restore_if_unsent(stmt, &client);
        return fail_with_tds(dbc, stmt, statement_handle, client, &e);
    }

    finish_execute_with_param_warning(
        dbc,
        stmt,
        statement_handle,
        client,
        "SQLExecDirectW",
        fractional_truncated,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::{SQL_NTS, SQL_NULL_HANDLE};
    use crate::handles::DescHandle;
    use crate::test_support::TestHandles;

    #[test]
    fn lob_reaches_wire_before_buffered_null_and_streaming_resumes_after_it() {
        use crate::api::exports::{SQLBindParameter, SQLExecDirectW, SQLParamData, SQLPutData};
        use crate::api::odbc_types::*;
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens_capturing};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let (client, sent) = tds_client_from_tokens_capturing(vec![done_no_more()]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.parent_dbc()
            .inner
            .lock()
            .unwrap()
            .wire
            .put_client_for_test(client);
        let mut indicators = [SQL_DATA_AT_EXEC; 3];
        let mut tokens = [0u8; 3];
        for (i, (c_type, sql_type, size)) in [
            (SQL_C_BINARY, SQL_VARBINARY, 0),
            (SQL_C_CHAR, SQL_INTEGER, 10),
            (SQL_C_BINARY, SQL_VARBINARY, 0),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                unsafe {
                    SQLBindParameter(
                        h.stmt,
                        (i + 1) as u16,
                        SQL_PARAM_INPUT,
                        c_type,
                        sql_type,
                        size,
                        0,
                        (&raw mut tokens[i]).cast(),
                        0,
                        &mut indicators[i],
                    )
                },
                SQL_SUCCESS
            );
        }
        let sql: Vec<u16> = "SELECT ?, ?, ?\0".encode_utf16().collect();
        assert_eq!(
            unsafe { SQLExecDirectW(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_NEED_DATA
        );
        let mut token = std::ptr::null_mut();
        let mut chunk = vec![0xABu8; 16 * 1024];
        for (i, token_byte) in tokens.iter_mut().enumerate() {
            assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
            assert_eq!(token, std::ptr::from_mut(token_byte).cast());
            let (ptr, len) = match i {
                0 => (chunk.as_mut_ptr().cast(), chunk.len() as SqlLen),
                1 => {
                    let wire = sent.lock().unwrap();
                    assert!(
                        wire.windows(64).any(|bytes| bytes == [0xAB; 64]),
                        "LOB data must already have been sent before the buffered value is supplied"
                    );
                    (std::ptr::null_mut(), SQL_NULL_DATA)
                }
                _ => (chunk.as_mut_ptr().cast(), 1),
            };
            assert_eq!(unsafe { SQLPutData(h.stmt, ptr, len) }, SQL_SUCCESS);
        }
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_SUCCESS);
        let wire = sent.lock().unwrap();
        // Positional INTN(4), NULL; positional BIGVARBINARY(max) header.
        let boundary = [0, 0, 0x26, 4, 0, 0, 0, 0xA5, 0xFF, 0xFF];
        assert!(wire.windows(boundary.len()).any(|bytes| bytes == boundary));
    }

    /// A canonical call whose fixed-row TVP has a cell supplied at execution
    /// streams the table: every named parameter is declared and sent, and the
    /// collected cell is written into its row.
    #[test]
    fn canonical_call_with_child_dae_streams_complete_named_parameters() {
        use crate::api::exports::{SQLBindParameter, SQLParamData, SQLPutData};
        use crate::api::odbc_types::*;
        use crate::handles::DbcHandle;
        for returns_status in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let (client, sent) =
                mssql_tds::test_client_support::tds_client_from_tokens_capturing(vec![
                    mssql_tds::test_client_support::done_no_more(),
                ]);
            dbc.inner.lock().unwrap().wire.put_client_for_test(client);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let ordinal = if returns_status { 2 } else { 1 };
            let mut rows = 1;
            let mut type_name: Vec<u16> = "dbo.test_table\0".encode_utf16().collect();
            assert_eq!(
                unsafe {
                    SQLBindParameter(
                        h.stmt,
                        ordinal,
                        SQL_PARAM_INPUT,
                        SQL_C_DEFAULT,
                        SQL_SS_TABLE,
                        1,
                        0,
                        type_name.as_mut_ptr().cast(),
                        SQL_NTS as SqlLen,
                        &mut rows,
                    )
                },
                SQL_SUCCESS
            );
            let mut scalar = 42i32;
            let mut scalar_length = 0;
            assert_eq!(
                unsafe {
                    SQLBindParameter(
                        h.stmt,
                        ordinal + 1,
                        SQL_PARAM_INPUT,
                        SQL_C_SLONG,
                        SQL_INTEGER,
                        0,
                        0,
                        (&mut scalar as *mut i32).cast(),
                        4,
                        &mut scalar_length,
                    )
                },
                SQL_SUCCESS
            );
            let mut status = 0i32;
            let mut status_length = 0;
            if returns_status {
                assert_eq!(
                    unsafe {
                        SQLBindParameter(
                            h.stmt,
                            1,
                            SQL_PARAM_OUTPUT,
                            SQL_C_SLONG,
                            SQL_INTEGER,
                            0,
                            0,
                            (&mut status as *mut i32).cast(),
                            4,
                            &mut status_length,
                        )
                    },
                    SQL_SUCCESS
                );
            }
            stmt.inner
                .lock()
                .unwrap()
                .vendor_attrs
                .store_param_focus(ordinal as usize);
            let mut value = *b"x";
            let mut length = SQL_DATA_AT_EXEC;
            assert_eq!(
                unsafe {
                    SQLBindParameter(
                        h.stmt,
                        1,
                        SQL_PARAM_INPUT,
                        SQL_C_CHAR,
                        SQL_VARCHAR,
                        1,
                        0,
                        value.as_mut_ptr().cast(),
                        1,
                        &mut length,
                    )
                },
                SQL_SUCCESS
            );
            stmt.inner.lock().unwrap().vendor_attrs.store_param_focus(0);
            let sql: Vec<u16> = if returns_status {
                "{? = call dbo.p(?, ?)}"
            } else {
                "{call dbo.p(?, ?)}"
            }
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
            assert_eq!(
                unsafe { sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
                SQL_NEED_DATA
            );
            {
                let state = stmt.inner.lock().unwrap();
                let dae = state.dae.as_ref().unwrap();
                assert!(!dae.deferred, "the table streams into the open RPC");
                assert!(dae.prebuilt.is_empty());
                assert_eq!(dae.tvp_row_counts.get(&(ordinal as usize - 1)), Some(&1));
            }
            let mut token = std::ptr::null_mut();
            assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
            assert_eq!(token, value.as_mut_ptr().cast());
            assert_eq!(
                unsafe { SQLPutData(h.stmt, value.as_mut_ptr().cast(), 1) },
                SQL_SUCCESS
            );
            assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_SUCCESS);

            let bytes = sent.lock().unwrap();
            let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
            let declaration: Vec<u8> = format!("@P{ordinal} [dbo.test_table] READONLY")
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            assert!(contains(&declaration), "the table is declared");
            // Row token, varchar(1) length and 'x', then the end of the rows.
            assert!(contains(&[0x01, 0x01, 0x00, b'x', 0x00]), "the row is sent");
            assert!(contains(&[0x26, 4, 4, 42, 0, 0, 0]), "the scalar follows");
        }
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        let sql: Vec<u16> = "SELECT 1"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe { sql_exec_direct_w(SQL_NULL_HANDLE, sql.as_ptr(), SQL_NTS.into()) };
        assert_eq!(ret, SQL_INVALID_HANDLE);
    }

    #[test]
    fn null_statement_text_returns_error() {
        let h = TestHandles::with_env_dbc_stmt();

        let ret = unsafe { sql_exec_direct_w(h.stmt, std::ptr::null(), SQL_NTS.into()) };
        assert_eq!(ret, SQL_ERROR);
    }

    #[test]
    fn disconnected_dbc_returns_error() {
        let h = TestHandles::with_env_dbc_stmt();

        let sql: Vec<u16> = "SELECT 1"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe { sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) };
        // DBC is not connected
        assert_eq!(ret, SQL_ERROR);
    }

    /// A statement awaiting `SQLPutData` is in the Need Data state, where the
    /// spec calls anything but SQLPutData/SQLParamData/SQLCancel a sequence
    /// error. Without the dedicated guard this falls through to the
    /// cursor-state check and reports 24000 instead.
    #[test]
    fn exec_direct_during_need_data_posts_hy010() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_EXEC_STARTED);
            state.dae = Some(crate::handles::stmt::DaeState::for_test(Vec::new(), None));
        }

        let sql: Vec<u16> = "SELECT 1"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        assert_eq!(
            unsafe { sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_ERROR
        );

        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY010);
    }

    #[test]
    fn exec_direct_clears_stale_pending_row_counts_even_on_failure() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        // Simulate a prior pure-DML batch that left per-statement counts queued.
        {
            let mut state = stmt.inner.lock().unwrap();
            state.row_count = 3;
            state.pending_row_counts = std::collections::VecDeque::from(vec![2, 1]);
        }

        let sql: Vec<u16> = "SELECT 1"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // Fails (not connected), but the stale row-count state must be cleared
        // at execute start so a later SQLMoreResults can't surface it.
        assert_eq!(
            unsafe { sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_ERROR
        );

        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.row_count, -1);
        assert!(state.pending_row_counts.is_empty());
    }

    #[test]
    fn exec_direct_clears_stale_prepared_plan() {
        use mssql_tds::connection::tds_client::PreparedStatement;

        use crate::handles::stmt::PreparedPlan;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(PreparedPlan {
                stmt: PreparedStatement::materialized_for_test(
                    "SELECT 1",
                    mssql_tds::connection::tds_client::StatementId::from_raw_for_test(42),
                ),
                marker_count: 0,
                original_sql: String::new(),
            });
            state.set_state(STMT_STATE_PREPARED);
        }

        let sql: Vec<u16> = "SELECT 2"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // Fails (not connected), but the prepared plan must already be reset.
        assert_eq!(
            unsafe { sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_ERROR
        );

        let state = stmt.inner.lock().unwrap();
        assert!(state.prepared.is_none());
        assert!(!state.has_state(STMT_STATE_PREPARED));
        // The superseded handle is queued for sp_unprepare. The flush never ran
        // here because the connection claim failed, so it remains pending.
        let orphaned = state
            .pending_unprepare
            .expect("superseded handle queued for release");
        assert_eq!(
            orphaned,
            mssql_tds::connection::tds_client::StatementId::from_raw_for_test(42)
        );
    }

    /// The `EXEC_STARTED` claim is what keeps the APD size and the STMT-side
    /// bind offset consistent (see `sql_exec_direct_w_safe`). The helper holds
    /// the APD lock, which parks staging inside the window rather than racing
    /// it, so the setter must already be refused by the time staging blocks.
    #[test]
    fn paramset_size_cannot_be_raised_during_exec_direct_staging() {
        use std::sync::mpsc;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt_addr = h.stmt as usize;
        let apd_addr = h.apd() as usize;
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let (rc_tx, rc_rx) = mpsc::channel::<SqlReturn>();

        let helper = std::thread::spawn(move || {
            let apd = unsafe { handle_from_raw::<DescHandle>(apd_addr as SqlHandle) };
            let stmt = unsafe { handle_from_raw::<StmtHandle>(stmt_addr as SqlHandle) };
            let guard = apd.inner.lock().unwrap();
            ready_tx.send(()).unwrap();

            let mut claimed = false;
            for _ in 0..100_000 {
                if stmt
                    .inner
                    .lock()
                    .map(|s| s.has_state(crate::handles::stmt::STMT_STATE_EXEC_STARTED))
                    .unwrap_or(false)
                {
                    claimed = true;
                    break;
                }
                std::thread::yield_now();
            }
            assert!(claimed, "staging must claim before it reads the APD");

            let rc = unsafe {
                crate::api::set_stmt_attr::sql_set_stmt_attr_w(
                    stmt_addr as SqlHandle,
                    crate::api::odbc_types::SQL_ATTR_PARAMSET_SIZE,
                    4 as crate::api::odbc_types::SqlPointer,
                    0,
                )
            };
            rc_tx.send(rc).unwrap();
            drop(guard);
        });

        ready_rx.recv().unwrap();
        // Fails on the unbound marker, well after the window under test.
        let sql: Vec<u16> = "SELECT ? AS v"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let _ = unsafe { sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) };
        helper.join().unwrap();

        assert_eq!(
            rc_rx.recv().unwrap(),
            SQL_ERROR,
            "raising the parameter set mid-staging must be refused"
        );
        let apd = unsafe { handle_from_raw::<DescHandle>(h.apd()) };
        assert_eq!(
            apd.inner.lock().unwrap().header.array_size,
            1,
            "the size staging read must still be the stored one"
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(
            !stmt
                .inner
                .lock()
                .unwrap()
                .has_state(crate::handles::stmt::STMT_STATE_EXEC_STARTED),
            "a failed staging must release the claim"
        );
    }

    #[test]
    fn unbound_parameter_marker_returns_07002() {
        let h = TestHandles::with_env_dbc_stmt();
        // SQL has one marker but no parameter is bound; the failure must be
        // posted before any state mutation and before the connection claim.
        let sql: Vec<u16> = "SELECT ? AS v"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe { sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) };
        assert_eq!(ret, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_07002);
        // A binding error must leave the statement unchanged — no EXEC_STARTED.
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
    }

    fn assert_return_status_binding_error(bind_return: bool, expected_state: [u8; 5]) {
        use crate::api::bind_param::sql_bind_parameter;
        use crate::api::odbc_types::{SQL_C_SLONG, SQL_INTEGER, SQL_PARAM_INPUT, SQL_SUCCESS};

        let h = TestHandles::with_env_dbc_stmt();
        let mut input = 7_i32;
        let mut input_ind = 0;
        let mut status = -1_i32;
        let mut status_ind = 0;
        for (ordinal, value, indicator) in [
            (2, &raw mut input, &raw mut input_ind),
            (1, &raw mut status, &raw mut status_ind),
        ] {
            if ordinal == 1 && !bind_return {
                continue;
            }
            assert_eq!(
                unsafe {
                    sql_bind_parameter(
                        h.stmt,
                        ordinal,
                        SQL_PARAM_INPUT,
                        SQL_C_SLONG,
                        SQL_INTEGER,
                        0,
                        0,
                        value.cast(),
                        0,
                        indicator,
                    )
                },
                SQL_SUCCESS
            );
        }
        let sql: Vec<u16> = "{?=call #return_binding(?)}"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        assert_eq!(
            unsafe { sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_ERROR
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(state.diag_records[0].sql_state, expected_state);
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
        assert_eq!(status, -1);
        assert_eq!(status_ind, 0);
    }

    #[test]
    fn execution_entry_points_reject_nonzero_tvp_focus_before_reading_buffers() {
        use crate::handles::stmt::PreparedPlan;
        use mssql_tds::connection::tds_client::{PreparedStatement, StatementId};

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.vendor_attrs.store_param_focus(1);
            state.prepared = Some(PreparedPlan {
                stmt: PreparedStatement::materialized_for_test(
                    "SELECT @P1",
                    StatementId::from_raw_for_test(42),
                ),
                marker_count: 1,
                original_sql: String::new(),
            });
        }
        let sql: Vec<u16> = "SELECT ?".encode_utf16().chain(Some(0)).collect();
        for direct in [true, false] {
            let rc = if direct {
                unsafe { crate::api::exports::SQLExecDirectW(h.stmt, sql.as_ptr(), SQL_NTS.into()) }
            } else {
                unsafe { crate::api::exports::SQLExecute(h.stmt) }
            };
            assert_eq!(rc, SQL_ERROR);
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY024);
            assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
        }
    }

    #[test]
    fn return_status_bound_as_input_returns_hy105() {
        assert_return_status_binding_error(true, SQLSTATE_HY105);
    }

    #[test]
    fn unbound_return_status_returns_07002() {
        assert_return_status_binding_error(false, SQLSTATE_07002);
    }

    /// Panics while holding the APD lock, leaving the mutex poisoned —
    /// mirrors `bind_param.rs`'s own `poison_apd` test helper.
    fn poison_apd(apd: crate::api::odbc_types::SqlHandle) {
        let handle = unsafe { handle_from_raw::<DescHandle>(apd) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = handle.inner.lock().unwrap();
            panic!("poison the apd lock");
        }));
    }

    /// A `snapshot_bound_params` failure (here, a poisoned APD) must still
    /// post an HY000 diagnostic, and post it as record 1 — not leave
    /// `SQLGetDiagRec` reporting `SQL_NO_DATA`, and not append after a stale
    /// record a previous call left behind (`free_errors` must run first).
    #[test]
    fn snapshot_failure_posts_hy000_as_the_first_diagnostic_record() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner
            .lock()
            .unwrap()
            .diag_records
            .push(crate::error::DiagRecord::new(SQLSTATE_07002, 0, "stale"));
        poison_apd(h.apd());

        let sql: Vec<u16> = "SELECT 1"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe { sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1, "stale record must be cleared");
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY000);
        assert!(
            state.diag_records[0]
                .message
                .contains("Internal error reading parameter bindings")
        );
        assert!(
            !state.has_state(STMT_STATE_EXEC_STARTED),
            "a failed snapshot must release the claim"
        );
    }

    #[test]
    fn exec_direct_on_small_stack() {
        use crate::api::exports::{SQLExecDirectW, SQLFetch, SQLFreeStmt, SQLGetData};
        use crate::api::odbc_types::{SQL_C_LONG, SQL_CLOSE, SQL_NO_DATA, SQL_SUCCESS, SqlLen};
        use crate::handles::dbc::DbcHandle;
        use mssql_mock_tds::QueryResponse;
        use std::time::Duration;

        // Debug/coverage builds need room for unoptimized frames; only release
        // builds enforce musl's 128 KiB application-thread stack budget.
        const STACK_BYTES: usize = if cfg!(debug_assertions) {
            512 * 1024
        } else {
            128 * 1024
        };

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = crate::test_support::connect_mock_server(
            dbc,
            "SELECT 1",
            QueryResponse::select_one().with_delay(Duration::from_millis(10)),
        );
        let stmt_addr = h.stmt as usize;

        // The owner retains the handle chain until the application thread joins.
        std::thread::Builder::new()
            .stack_size(STACK_BYTES)
            .spawn(move || {
                let stmt = stmt_addr as SqlHandle;
                let sql: Vec<u16> = "SELECT 1\0".encode_utf16().collect();
                for _ in 0..3 {
                    assert_eq!(
                        unsafe { SQLExecDirectW(stmt, sql.as_ptr(), SQL_NTS.into()) },
                        SQL_SUCCESS
                    );
                    assert_eq!(unsafe { SQLFetch(stmt) }, SQL_SUCCESS);
                    let mut value = 0i32;
                    let mut length: SqlLen = 0;
                    assert_eq!(
                        unsafe {
                            SQLGetData(
                                stmt,
                                1,
                                SQL_C_LONG,
                                std::ptr::from_mut(&mut value).cast(),
                                SqlLen::try_from(size_of::<i32>()).unwrap(),
                                &mut length,
                            )
                        },
                        SQL_SUCCESS
                    );
                    assert_eq!(value, 1);
                    assert_eq!(length, SqlLen::try_from(size_of::<i32>()).unwrap());
                    assert_eq!(unsafe { SQLFetch(stmt) }, SQL_NO_DATA);
                    assert_eq!(unsafe { SQLFreeStmt(stmt, SQL_CLOSE) }, SQL_SUCCESS);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// `TextLength` is a `SQLINTEGER`. Read as 16 bits, 40000 and 65536 became
    /// empty text, 70000 a 4464-unit prefix, and 65533 `SQL_NTS`. Only the
    /// exact text matches the mock's registered row-returning response.
    #[test]
    fn exec_direct_reads_text_length_beyond_i16() {
        use crate::api::exports::{SQLExecDirectW, SQLFetch, SQLFreeStmt, SQLGetData};
        use crate::api::odbc_types::{SQL_C_LONG, SQL_CLOSE, SQL_SUCCESS, SqlLen};
        use crate::handles::dbc::DbcHandle;
        use mssql_mock_tds::QueryResponse;

        for len in [32_767, 32_768, 40_000, 65_533, 65_536, 70_000] {
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let (text, buffer) = crate::test_support::padded_statement_text(len);
            let _server =
                crate::test_support::connect_mock_server(dbc, &text, QueryResponse::select_one());

            let text_length = SqlInteger::try_from(len).unwrap();
            assert_eq!(
                unsafe { SQLExecDirectW(h.stmt, buffer.as_ptr(), text_length) },
                SQL_SUCCESS,
                "TextLength {len}"
            );
            assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_SUCCESS, "TextLength {len}");
            let mut value = 0i32;
            let mut indicator: SqlLen = 0;
            assert_eq!(
                unsafe {
                    SQLGetData(
                        h.stmt,
                        1,
                        SQL_C_LONG,
                        std::ptr::from_mut(&mut value).cast(),
                        SqlLen::try_from(size_of::<i32>()).unwrap(),
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(value, 1, "TextLength {len}");
            assert_eq!(unsafe { SQLFreeStmt(h.stmt, SQL_CLOSE) }, SQL_SUCCESS);
        }
    }

    /// The DM rejects these with HY090 before the driver sees them, so the
    /// driver only asserts the contract, as msodbcsql relies on it too. The
    /// mock answers any batch, so only the assert keeps this an error.
    #[cfg(debug_assertions)]
    #[test]
    fn negative_text_length_other_than_nts_violates_dm_contract() {
        use crate::handles::dbc::DbcHandle;
        use mssql_mock_tds::QueryResponse;

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server =
            crate::test_support::connect_mock_server(dbc, "SELECT 1", QueryResponse::select_one());
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();

        for text_length in [-1, -2, -4, -32_768, SqlInteger::MIN] {
            assert_eq!(
                unsafe { crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), text_length) },
                SQL_ERROR,
                "TextLength {text_length}"
            );
            let state = stmt.inner.lock().unwrap();
            assert!(state.diag_records.is_empty(), "TextLength {text_length}");
            assert!(!state.has_state(STMT_STATE_EXEC_STARTED | STMT_STATE_CURSOR_OPEN));
            drop(state);
            assert!(dbc.inner.lock().unwrap().wire.owner().is_none());
        }

        assert_eq!(
            unsafe { crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), 8) },
            crate::api::odbc_types::SQL_SUCCESS
        );
        assert_eq!(
            unsafe { crate::api::SQLFreeStmt(h.stmt, crate::api::odbc_types::SQL_CLOSE) },
            crate::api::odbc_types::SQL_SUCCESS
        );
    }

    /// A plain batch whose first statement is a no-row result (DML row count)
    /// followed by more statements leaves the cursor open with zero columns and
    /// the connection busy, so SQLMoreResults can advance past it (msodbcsql
    /// statement-wise parity). Exercises the `finish_execute` no-row branch.
    #[test]
    fn exec_direct_norow_statement_keeps_cursor_open_and_busy() {
        use crate::api::odbc_types::SQL_SUCCESS;
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_more_with_count, done_no_more, tds_client_from_tokens,
        };

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        // Batch response: a DML statement (row count + MORE) then a trailing
        // SELECT. The first statement surfaces as a no-row result with the batch
        // still open.
        let client = tds_client_from_tokens(vec![
            done_more_with_count(5),
            col_metadata_empty(),
            done_no_more(),
        ]);
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
            // active_stmt stays None => connection idle and claimable.
        }

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let ret = sql_exec_direct_w_safe(h.stmt, stmt, "UPDATE t SET x = 1; SELECT 1".to_string());
        assert_eq!(ret, SQL_SUCCESS);

        let ss = stmt.inner.lock().unwrap();
        assert!(ss.has_state(STMT_STATE_CURSOR_OPEN));
        assert!(ss.column_metadata.is_empty());
        drop(ss);

        // Connection stays busy on this statement with the client returned.
        let ds = dbc.inner.lock().unwrap();
        assert_eq!(ds.wire.statement_owner(), Some(h.stmt));
        assert!(ds.wire.client().is_some());
    }

    #[test]
    fn exec_direct_preserves_batch_after_statement_error() {
        use crate::api::more_results::sql_more_results;
        use crate::api::odbc_types::{SQL_ERROR, SQL_SUCCESS};
        use crate::error::sort_diagnostics;
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_more, done_no_more, info, sql_error, tds_client_from_tokens,
        };

        let handles = TestHandles::with_env_dbc_stmt();
        handles.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
        let client = tds_client_from_tokens(vec![
            info(8153, 10, "before error"),
            sql_error(50000, 16, "first statement failed"),
            done_more(),
            col_metadata_empty(),
            done_no_more(),
        ]);
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
        }

        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        assert_eq!(
            sql_exec_direct_w_safe(handles.stmt, stmt, "RAISERROR(...); SELECT 1".to_string()),
            SQL_ERROR
        );
        {
            let mut state = stmt.inner.lock().unwrap();
            assert!(state.has_state(STMT_STATE_CURSOR_OPEN));
            assert!(state.error_result);
            sort_diagnostics(&mut state);
            assert_eq!(state.diag_records[0].native_error, 8153);
            assert!(
                state
                    .diag_records
                    .iter()
                    .any(|record| record.native_error == 50000)
            );
        }
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(handles.stmt)
        );
        assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_SUCCESS);
    }

    /// The error of a batch's only statement arrives before its DONE. Reading
    /// that DONE shows nothing follows, so the connection is free and the
    /// statement can run again, as with msodbcsql. The completion may carry an
    /// XACT_ABORT rollback, or close an `EXEC` with RETURNSTATUS and DONEPROC.
    /// A row set failing before its first row inside `sp_executesql` returns
    /// its error from its DONEINPROC, and the procedure's tail still ends the
    /// batch (msodbcsql 18.07.0001).
    #[test]
    fn exec_direct_releases_the_connection_when_the_failed_statement_ends_the_batch() {
        use crate::api::odbc_types::{SQL_ERROR, SQL_SUCCESS};
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::test_client_support::{
            col_metadata, col_metadata_empty, done_in_proc_more, done_in_proc_more_error,
            done_no_more, done_proc_no_more, env_change_rollback_transaction, int_columns,
            return_status, sql_error, tds_client_from_tokens,
        };

        let divide_by_zero = || sql_error(8134, 16, "Divide by zero error encountered.");
        let failures = [
            vec![
                divide_by_zero(),
                env_change_rollback_transaction(),
                done_no_more(),
            ],
            vec![
                divide_by_zero(),
                done_in_proc_more(),
                return_status(-6),
                done_proc_no_more(),
            ],
            vec![
                col_metadata(int_columns(1)),
                divide_by_zero(),
                done_in_proc_more_error(),
                return_status(8134),
                done_proc_no_more(),
            ],
        ];
        for mut tokens in failures {
            let handles = TestHandles::with_env_dbc_stmt();
            handles.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
            tokens.extend([col_metadata_empty(), done_no_more()]);
            dbc.inner
                .lock()
                .unwrap()
                .wire
                .put_client_for_test(tds_client_from_tokens(tokens));

            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            assert_eq!(
                sql_exec_direct_w_safe(handles.stmt, stmt, "SELECT 1/0".to_string()),
                SQL_ERROR
            );
            {
                let state = stmt.inner.lock().unwrap();
                assert!(!state.has_state(STMT_STATE_CURSOR_OPEN));
                assert!(!state.error_result);
                assert!(state.diag_records.iter().any(|d| d.native_error == 8134));
            }
            assert_eq!(dbc.inner.lock().unwrap().wire.statement_owner(), None);
            assert_eq!(
                sql_exec_direct_w_safe(handles.stmt, stmt, "SELECT 1".to_string()),
                SQL_SUCCESS
            );
        }
    }

    /// A statement inside `EXEC` fails while a later one is still running.
    /// msodbcsql 18.07.0001 reports the error after its short look-ahead, and
    /// the next SQLMoreResults reaches the later result. The look-ahead must
    /// neither wait for that statement nor abandon it, whether SQLExecDirect or
    /// SQLMoreResults meets the failure.
    #[test]
    fn a_delayed_procedure_tail_is_left_for_more_results() {
        use crate::api::more_results::sql_more_results;
        use crate::api::odbc_types::{SQL_ERROR, SQL_NO_DATA, SQL_SUCCESS};
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::test_client_support::{
            col_metadata, done_in_proc_more, done_more_select_with_count, done_proc_no_more,
            int_columns, return_status, sql_error, tds_client_pausing_before,
        };

        for earlier_result in [false, true] {
            let mut tokens = Vec::new();
            let mut rowsets = Vec::new();
            if earlier_result {
                tokens.extend([col_metadata(int_columns(1)), done_more_select_with_count(1)]);
                rowsets.push(vec![vec![841]]);
            }
            let pause_before = tokens.len() + 2;
            tokens.extend([
                sql_error(50000, 16, "review842_first"),
                done_in_proc_more(),
                col_metadata(int_columns(1)),
                done_in_proc_more(),
                return_status(0),
                done_proc_no_more(),
            ]);
            rowsets.push(vec![vec![842]]);
            let handles = TestHandles::with_env_dbc_stmt();
            handles.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
            dbc.inner
                .lock()
                .unwrap()
                .wire
                .put_client_for_test(tds_client_pausing_before(tokens, rowsets, pause_before));
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };

            let rc = sql_exec_direct_w_safe(handles.stmt, stmt, "EXEC('...')".to_string());
            if earlier_result {
                assert_eq!(rc, SQL_SUCCESS);
                assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_ERROR);
            } else {
                assert_eq!(rc, SQL_ERROR);
            }
            assert!(
                stmt.inner
                    .lock()
                    .unwrap()
                    .diag_records
                    .iter()
                    .any(|d| d.native_error == 50000)
            );
            assert_eq!(
                dbc.inner.lock().unwrap().wire.statement_owner(),
                Some(handles.stmt)
            );
            assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_SUCCESS);
            assert_eq!(unsafe { sql_more_results(handles.stmt) }, SQL_NO_DATA);
            assert_eq!(dbc.inner.lock().unwrap().wire.statement_owner(), None);
        }
    }

    /// A mapped warning that arrives before a mapped error has the same
    /// priority, so only the arrival order the client records keeps it first,
    /// as msodbcsql reports them.
    #[test]
    fn equal_priority_diagnostics_keep_their_arrival_order() {
        use crate::api::get_diag::sql_get_diag_rec_w;
        use crate::api::odbc_types::{SQL_ERROR, SQL_HANDLE_STMT, SQL_NO_DATA, SqlInteger};
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::test_client_support::{
            done_no_more, info, sql_error, tds_client_from_tokens,
        };

        let handles = TestHandles::with_env_dbc_stmt();
        handles.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .put_client_for_test(tds_client_from_tokens(vec![
                info(
                    8153,
                    10,
                    "Warning: Null value is eliminated by an aggregate.",
                ),
                sql_error(8134, 16, "Divide by zero error encountered."),
                done_no_more(),
            ]));
        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        assert_eq!(
            sql_exec_direct_w_safe(handles.stmt, stmt, "SELECT 1/0".to_string()),
            SQL_ERROR
        );

        let mut natives = Vec::new();
        for record in 1.. {
            let mut native: SqlInteger = 0;
            let rc = unsafe {
                sql_get_diag_rec_w(
                    SQL_HANDLE_STMT,
                    handles.stmt,
                    record,
                    std::ptr::null_mut(),
                    &mut native,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                )
            };
            if rc == SQL_NO_DATA {
                break;
            }
            natives.push(native);
        }
        assert_eq!(natives, [8153, 8134]);
    }

    /// `SQL_ATTR_QUERY_TIMEOUT` must actually bound the wait for a response,
    /// not just reach `ExecuteOptions` — see mssql-rs#439, where the timeout
    /// was silently dropped on the floor instead of bounding a statement
    /// blocked server-side (e.g. behind another session's row lock).
    ///
    /// Drives the real `SQLExecDirectW` code path (`claim_connection`,
    /// `apply_statement_options`, the elapsed-time deduction, and the
    /// final `execute`) against a real `TdsClient` connected to a mock TDS
    /// server that holds its response for `RESPONSE_DELAY` — far longer than
    /// the statement's configured timeout. Reverting the timeout wiring back
    /// to `ExecuteOptions::default()` would make this test take the full
    /// `RESPONSE_DELAY` and return `SQL_SUCCESS`/`1222` instead of the prompt
    /// `HYT00` asserted here, so it fails if the plumbing regresses.
    #[test]
    fn exec_direct_query_timeout_bounds_a_longer_server_delay() {
        use crate::handles::dbc::DbcHandle;
        use mssql_mock_tds::{QueryResponse, TerminalError};
        use std::time::{Duration, Instant};

        const RESPONSE_DELAY: Duration = Duration::from_secs(8);
        const STMT_TIMEOUT_SECS: u32 = 1;
        // Comfortably above STMT_TIMEOUT_SECS plus connection/RTT overhead,
        // comfortably below RESPONSE_DELAY — the gap is what proves the
        // statement timeout, not the server delay, ended the wait.
        const BOUND: Duration = Duration::from_secs(5);
        const SELECT_SQL: &str = "SELECT * FROM ##t WHERE id = 1";

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _mock_server = crate::test_support::connect_mock_server(
            dbc,
            SELECT_SQL,
            QueryResponse::error_only(TerminalError::new(
                1222,
                16,
                "Lock request time out period exceeded.",
            ))
            .with_delay(RESPONSE_DELAY),
        );

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().query_timeout = STMT_TIMEOUT_SECS;

        let started = Instant::now();
        let ret = sql_exec_direct_w_safe(h.stmt, stmt, SELECT_SQL.to_string());
        let elapsed = started.elapsed();

        assert_eq!(ret, SQL_ERROR);
        assert!(
            elapsed < BOUND,
            "SQLExecDirectW took {elapsed:?} — a {STMT_TIMEOUT_SECS}s SQL_ATTR_QUERY_TIMEOUT \
             must bound the wait well below the server's {RESPONSE_DELAY:?} delay"
        );
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state, *b"HYT00",
            "a query-timeout expiry must report HYT00, got {:?}",
            state.diag_records[0].sql_state
        );
    }

    /// `SQL_ATTR_QUERY_TIMEOUT` must also bound the implicit transaction begin
    /// `apply_statement_options` sends before the statement itself when
    /// the connection is in manual-commit mode — mirroring msodbcsql's
    /// `CheckOptions`/`ExecTMRImmediate` (`sqlccmd.cpp:10572-10585`), which
    /// passes the statement's own query timeout to that TM request. Unlike
    /// `exec_direct_query_timeout_bounds_a_longer_server_delay` above (which
    /// delays the query response), this delays only the server's answer to
    /// the Begin request, via the mock server's reserved
    /// `TM_BEGIN_DELAY_KEY`, so it fails if the timeout wiring into
    /// `apply_statement_options` regresses even though the query step
    /// itself is untouched.
    #[test]
    fn exec_direct_query_timeout_bounds_a_delayed_implicit_transaction_begin() {
        use crate::handles::dbc::DbcHandle;
        use mssql_mock_tds::QueryResponse;
        use std::time::{Duration, Instant};

        const BEGIN_DELAY: Duration = Duration::from_secs(8);
        const STMT_TIMEOUT_SECS: u32 = 1;
        // Comfortably above STMT_TIMEOUT_SECS plus connection/RTT overhead,
        // comfortably below BEGIN_DELAY — the gap is what proves the
        // statement timeout, not the server delay, ended the wait.
        const BOUND: Duration = Duration::from_secs(5);
        const SELECT_SQL: &str = "SELECT * FROM ##t WHERE id = 1";

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mock_server =
            crate::test_support::connect_mock_server(dbc, SELECT_SQL, QueryResponse::select_one());
        mock_server.set_tm_begin_delay(BEGIN_DELAY);
        // Manual-commit mode with no transaction open yet is what makes
        // `apply_statement_options` send a real Begin request instead of
        // returning immediately.
        dbc.inner.lock().unwrap().autocommit = false;

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().query_timeout = STMT_TIMEOUT_SECS;

        let started = Instant::now();
        let ret = sql_exec_direct_w_safe(h.stmt, stmt, SELECT_SQL.to_string());
        let elapsed = started.elapsed();

        assert_eq!(ret, SQL_ERROR);
        assert!(
            elapsed < BOUND,
            "SQLExecDirectW took {elapsed:?} — a {STMT_TIMEOUT_SECS}s SQL_ATTR_QUERY_TIMEOUT \
             must bound the implicit transaction begin well below the server's \
             {BEGIN_DELAY:?} delay"
        );
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state, *b"HYT00",
            "a query-timeout expiry must report HYT00, got {:?}",
            state.diag_records[0].sql_state
        );
    }

    #[test]
    fn unprepare_and_begin_exhaust_budget_before_textsize() {
        use crate::handles::DbcHandle;
        use crate::test_support::{arm_pending_unprepare, connect_mock_server};
        use mssql_mock_tds::QueryResponse;
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let server =
            connect_mock_server(dbc, "SET TEXTSIZE 8000", QueryResponse::new(vec![], vec![]));
        // Neither request exhausts the one-second timeout by itself.
        let delay = Duration::from_millis(600);
        server.set_rpc_delay(delay);
        server.set_tm_begin_delay(delay);
        arm_pending_unprepare(dbc, stmt);
        dbc.inner.lock().unwrap().autocommit = false;
        stmt.inner.lock().unwrap().query_timeout = 1;
        stmt.max_length.store(8000, Ordering::Relaxed);

        assert_eq!(
            SQL_ERROR,
            sql_exec_direct_w_safe(h.stmt, stmt, "SELECT 1".into())
        );
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            *b"HYT00"
        );
        let state = dbc.inner.lock().unwrap();
        assert!(state.local_tran_started);
        assert_eq!(
            state.applied_max_length,
            Some(0),
            "SET TEXTSIZE must not run"
        );
    }

    /// SQL Server compiles variable assignment as a SQLSELECT command carrying
    /// DONE_COUNT. `SQLExecDirect` must skip past it and open the following row
    /// set, so an immediate `SQLFetch` succeeds instead of failing with 24000.
    #[test]
    fn exec_direct_skips_assignment_count_and_opens_rowset() {
        use crate::api::odbc_types::SQL_SUCCESS;
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::test_client_support::{
            col_metadata, done_more_select_with_count, done_no_more, int_columns,
            tds_client_from_tokens,
        };

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let client = tds_client_from_tokens(vec![
            done_more_select_with_count(1),
            col_metadata(int_columns(1)),
            done_no_more(),
        ]);
        dbc.inner.lock().unwrap().wire.put_client_for_test(client);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let ret = sql_exec_direct_w_safe(
            h.stmt,
            stmt,
            "DECLARE @out int = 1; EXEC dbo.p;".to_string(),
        );

        assert_eq!(ret, SQL_SUCCESS);
        let state = stmt.inner.lock().unwrap();
        assert!(state.has_state(STMT_STATE_CURSOR_OPEN));
        assert_eq!(state.column_metadata.len(), 1);
        assert_eq!(state.row_count, -1);
    }

    /// A no-row statement that also produced a message surfaces its diagnostics
    /// with SQL_SUCCESS_WITH_INFO from the `finish_execute` no-row branch.
    #[test]
    fn exec_direct_norow_statement_with_message_returns_success_with_info() {
        use crate::api::odbc_types::SQL_SUCCESS_WITH_INFO;
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_more_with_count, done_no_more, info, tds_client_from_tokens,
        };

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let client = tds_client_from_tokens(vec![
            info(0, 0, "print in batch"),
            done_more_with_count(1),
            col_metadata_empty(),
            done_no_more(),
        ]);
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
        }

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let ret = sql_exec_direct_w_safe(
            h.stmt,
            stmt,
            "PRINT 'x'; UPDATE t SET x = 1; SELECT 1".to_string(),
        );
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert!(stmt.inner.lock().unwrap().has_state(STMT_STATE_CURSOR_OPEN));
    }

    /// A statement handle reused for a new execute after its previous cursor
    /// was fetched to exhaustion (AB#47508's `result_set_exhausted` flag) must
    /// not carry that flag — or a stale `pending_fetch_error` from that same
    /// previous result set — into the new result set. Otherwise the very
    /// first `SQLFetch` on the fresh cursor would wrongly report
    /// `SQL_NO_DATA`, or worse, wrongly fail with an error left over from an
    /// entirely different, already-finished query.
    #[test]
    fn exec_direct_row_returning_clears_a_stale_exhausted_flag() {
        use crate::api::odbc_types::SQL_SUCCESS;
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::error::Error as TdsError;
        use mssql_tds::test_client_support::{col_metadata_empty, tds_client_from_tokens};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let client = tds_client_from_tokens(vec![col_metadata_empty()]);
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
        }
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut ss = stmt.inner.lock().unwrap();
            ss.result_set_exhausted = true;
            ss.pending_fetch_error = Some(TdsError::ProtocolError("stale".to_string()));
        }

        let ret = sql_exec_direct_w_safe(h.stmt, stmt, "SELECT 1".to_string());

        assert_eq!(ret, SQL_SUCCESS);
        let ss = stmt.inner.lock().unwrap();
        assert!(!ss.result_set_exhausted);
        assert!(ss.pending_fetch_error.is_none());
    }

    /// **Blocking, found in review**: `finish_execute`'s pure-DML branch (no
    /// result set, wire fully drained) was the only one of its three
    /// terminal branches that did not reset `result_set_exhausted`,
    /// `batch_exhausted` and `pending_fetch_error` — the sibling
    /// "statement-wise navigation" and "row-returning" branches both do.
    /// Reusing a statement handle for a pure-DML re-execute after those were
    /// left stale by a previous query could fast-path `SQLMoreResults` or
    /// surface the previous query's deferred error against the new query.
    #[test]
    fn exec_direct_pure_dml_clears_stale_exhausted_and_pending_error() {
        use crate::api::odbc_types::SQL_SUCCESS;
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::error::Error as TdsError;
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        // No COLMETADATA at all, terminal DONE: a pure-DML, last/only
        // statement in the batch — routes to finish_execute's third branch.
        let client = tds_client_from_tokens(vec![done_no_more()]);
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
        }
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut ss = stmt.inner.lock().unwrap();
            // As if a previous query's read-ahead exhausted the whole batch
            // and left a deferred error on the reused handle.
            ss.result_set_exhausted = true;
            ss.batch_exhausted = true;
            ss.pending_fetch_error = Some(TdsError::ProtocolError("stale".to_string()));
        }

        let ret = sql_exec_direct_w_safe(h.stmt, stmt, "UPDATE t1 SET x = 1".to_string());

        assert_eq!(ret, SQL_SUCCESS);
        let ss = stmt.inner.lock().unwrap();
        assert!(!ss.result_set_exhausted);
        assert!(
            !ss.batch_exhausted,
            "must not fast-path this new query's SQLMoreResults to SQL_NO_DATA"
        );
        assert!(ss.pending_fetch_error.is_none());
    }

    /// Connects `h`'s DBC to `mock` with `MARS_Connection=Yes`.
    fn connect_mars(h: &TestHandles, mock: &crate::test_support::MockServer) {
        use crate::api::driver_connect::sql_driver_connect_w;
        use crate::api::odbc_types::{SQL_DRIVER_NOPROMPT, SQL_SUCCESS, SqlSmallInt};

        let addr = mock.local_addr();
        let conn_str = crate::test_support::cs(&format!(
            "Server={},{};UID=sa;<PW>=MockPass123!;Encrypt=no;TrustServerCertificate=yes;MARS_Connection=Yes",
            addr.ip(),
            addr.port()
        ));
        let wide: Vec<u16> = conn_str.encode_utf16().chain(std::iter::once(0)).collect();
        let rc = unsafe {
            sql_driver_connect_w(
                h.dbc,
                std::ptr::null_mut(),
                wide.as_ptr(),
                (wide.len() - 1) as SqlSmallInt,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(rc, SQL_SUCCESS, "MARS SQLDriverConnectW failed");
    }

    /// End-to-end MARS ODBC test against `mssql-mock-tds`:
    /// connects with `MARS_Connection=Yes`, asserts `SQL_COPT_SS_MARS_ENABLED == 1`
    /// and `SQL_ACTIVE_STATEMENTS == 1` (as msodbcsql reports under MARS),
    /// executes two statements concurrently on the same DBC, interleaves
    /// `SQLFetch`/`SQLGetData` across both without `HY000` busy errors, closes
    /// both, arms `SQL_ATTR_RESET_CONNECTION`, and executes a post-reset query.
    #[test]
    fn mars_two_statements_execute_fetch_and_reset_concurrently() {
        use crate::api::close_cursor::sql_close_cursor;
        use crate::api::disconnect::sql_disconnect;
        use crate::api::fetch::sql_fetch;
        use crate::api::get_connect_attr::sql_get_connect_attr_w;
        use crate::api::get_data::sql_get_data;
        use crate::api::get_info::sql_get_info_w;
        use crate::api::odbc_types::{
            SQL_ACTIVE_STATEMENTS, SQL_ATTR_RESET_CONNECTION, SQL_C_SLONG,
            SQL_COPT_SS_MARS_ENABLED, SQL_NO_DATA, SQL_RESET_CONNECTION_YES, SQL_SUCCESS, SqlLen,
            SqlPointer,
        };
        use crate::api::set_connect_attr::sql_set_connect_attr_w;
        use crate::test_support::MockServer;
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let mock = MockServer::start();
        mock.register_query(
            "SELECT A",
            QueryResponse::new(
                vec![ColumnDefinition::new("a", SqlDataType::Int)],
                vec![
                    Row::new(vec![ColumnValue::Int(11)]),
                    Row::new(vec![ColumnValue::Int(12)]),
                ],
            ),
        );
        mock.register_query(
            "SELECT B",
            QueryResponse::new(
                vec![ColumnDefinition::new("b", SqlDataType::Int)],
                vec![
                    Row::new(vec![ColumnValue::Int(21)]),
                    Row::new(vec![ColumnValue::Int(22)]),
                ],
            ),
        );
        mock.register_query(
            "SELECT AFTER_RESET",
            QueryResponse::new(
                vec![ColumnDefinition::new("r", SqlDataType::Int)],
                vec![Row::new(vec![ColumnValue::Int(99)])],
            ),
        );

        let mut h = TestHandles::with_env_dbc();
        connect_mars(&h, &mock);

        // Verify SQL_COPT_SS_MARS_ENABLED == 1 and SQL_ACTIVE_STATEMENTS == 1.
        let mut mars_out: u32 = 0;
        assert_eq!(
            unsafe {
                sql_get_connect_attr_w(
                    h.dbc,
                    SQL_COPT_SS_MARS_ENABLED,
                    (&raw mut mars_out).cast::<std::ffi::c_void>(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(mars_out, 1);

        let mut active_stmts: u16 = 99;
        assert_eq!(
            unsafe {
                sql_get_info_w(
                    h.dbc,
                    SQL_ACTIVE_STATEMENTS,
                    (&raw mut active_stmts).cast::<std::ffi::c_void>(),
                    2,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(active_stmts, 1);

        // Allocate two HSTMTs on the same MARS DBC and execute both concurrently!
        let stmt1 = h.alloc_extra_stmt();
        let stmt2 = h.alloc_extra_stmt();
        let s1_ref = unsafe { handle_from_raw::<StmtHandle>(stmt1) };
        let s2_ref = unsafe { handle_from_raw::<StmtHandle>(stmt2) };
        assert_eq!(
            sql_exec_direct_w_safe(stmt1, s1_ref, "SELECT A".to_string()),
            SQL_SUCCESS
        );
        assert_eq!(
            sql_exec_direct_w_safe(stmt2, s2_ref, "SELECT B".to_string()),
            SQL_SUCCESS
        );

        let fetch_int = |stmt: crate::api::odbc_types::SqlHandle| -> Option<i32> {
            let rc = unsafe { sql_fetch(stmt) };
            if rc == SQL_NO_DATA {
                return None;
            }
            assert_eq!(rc, SQL_SUCCESS);
            let mut val: i32 = 0;
            let mut ind: SqlLen = 0;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        stmt,
                        1,
                        SQL_C_SLONG,
                        (&raw mut val).cast::<std::ffi::c_void>(),
                        size_of::<i32>() as SqlLen,
                        &raw mut ind,
                    )
                },
                SQL_SUCCESS
            );
            Some(val)
        };

        // Interleave fetches across both statements simultaneously!
        assert_eq!(fetch_int(stmt1), Some(11));
        assert_eq!(fetch_int(stmt2), Some(21));
        assert_eq!(fetch_int(stmt1), Some(12));
        assert_eq!(fetch_int(stmt2), Some(22));
        assert_eq!(fetch_int(stmt1), None);
        assert_eq!(fetch_int(stmt2), None);

        assert_eq!(unsafe { sql_close_cursor(stmt1) }, SQL_SUCCESS);
        assert_eq!(unsafe { sql_close_cursor(stmt2) }, SQL_SUCCESS);

        // Arm SQL_ATTR_RESET_CONNECTION and run a post-reset query.
        assert_eq!(
            unsafe {
                sql_set_connect_attr_w(
                    h.dbc,
                    SQL_ATTR_RESET_CONNECTION,
                    SQL_RESET_CONNECTION_YES as usize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            sql_exec_direct_w_safe(stmt1, s1_ref, "SELECT AFTER_RESET".to_string()),
            SQL_SUCCESS
        );
        assert_eq!(fetch_int(stmt1), Some(99));
        assert_eq!(unsafe { sql_close_cursor(stmt1) }, SQL_SUCCESS);

        assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
    }

    /// Waiting for a MARS session belongs to the call that waits: behind another
    /// statement carrying a connection reset, a statement's wait ends with its
    /// `SQL_ATTR_QUERY_TIMEOUT` (HYT00) or `SQLCancel` (HY008), and a
    /// connection attribute's with `SQL_ATTR_CONNECTION_TIMEOUT` (HYT00),
    /// instead of lasting until the reset is acknowledged.
    #[test]
    fn mars_session_wait_ends_with_the_callers_timeout_or_cancel() {
        use crate::api::disconnect::sql_disconnect;
        use crate::api::odbc_types::{
            SQL_ATTR_CONNECTION_TIMEOUT, SQL_ATTR_RESET_CONNECTION, SQL_ATTR_TXN_ISOLATION,
            SQL_ERROR, SQL_RESET_CONNECTION_YES, SQL_SUCCESS, SQL_TXN_SERIALIZABLE, SqlPointer,
        };
        use crate::api::set_connect_attr::sql_set_connect_attr_w;
        use crate::handles::dbc::DbcHandle;
        use crate::test_support::MockServer;
        use mssql_mock_tds::QueryResponse;
        use std::time::{Duration, Instant};

        // Each bounded wait ends well before the reset it waits behind.
        const RESET_ANSWERED_AFTER: Duration = Duration::from_secs(5);
        const BOUND: Duration = Duration::from_millis(2500);

        let mock = MockServer::start();
        mock.register_query(
            "SELECT SLOW",
            QueryResponse::select_one().with_delay(RESET_ANSWERED_AFTER),
        );
        let mut h = TestHandles::with_env_dbc();
        connect_mars(&h, &mock);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let carrier = h.alloc_extra_stmt();
        let timed = h.alloc_extra_stmt();
        let cancelled = h.alloc_extra_stmt();
        let timed_ref = unsafe { handle_from_raw::<StmtHandle>(timed) };
        let cancelled_ref = unsafe { handle_from_raw::<StmtHandle>(cancelled) };
        timed_ref.inner.lock().unwrap().query_timeout = 1;
        let set_connect_attr = |attribute, value: usize| unsafe {
            sql_set_connect_attr_w(h.dbc, attribute, value as SqlPointer, 0)
        };
        assert_eq!(
            set_connect_attr(SQL_ATTR_CONNECTION_TIMEOUT, 1),
            SQL_SUCCESS
        );
        assert_eq!(
            set_connect_attr(SQL_ATTR_RESET_CONNECTION, SQL_RESET_CONNECTION_YES as usize),
            SQL_SUCCESS
        );

        std::thread::scope(|scope| {
            let carrier_raw = carrier as usize;
            let carrying = scope.spawn(move || {
                let stmt = unsafe { handle_from_raw::<StmtHandle>(carrier_raw as SqlHandle) };
                sql_exec_direct_w_safe(carrier_raw as SqlHandle, stmt, "SELECT SLOW".to_string())
            });
            mock.wait_for_mars_resets(1);

            let started = Instant::now();
            let rc = sql_exec_direct_w_safe(timed, timed_ref, "SELECT 1".to_string());
            let elapsed = started.elapsed();
            assert_eq!(rc, SQL_ERROR);
            assert!(elapsed < BOUND, "{elapsed:?}");
            assert_eq!(
                timed_ref.inner.lock().unwrap().diag_records[0].sql_state,
                *b"HYT00"
            );

            let started = Instant::now();
            let rc = set_connect_attr(SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE as usize);
            let elapsed = started.elapsed();
            assert_eq!(rc, SQL_ERROR);
            assert!(elapsed < BOUND, "{elapsed:?}");
            assert_eq!(
                dbc.inner.lock().unwrap().diag_records[0].sql_state,
                *b"HYT00"
            );

            let cancelled_raw = cancelled as usize;
            let canceller = scope.spawn(move || {
                let stmt = unsafe { handle_from_raw::<StmtHandle>(cancelled_raw as SqlHandle) };
                let deadline = Instant::now() + Duration::from_secs(5);
                while !stmt.cancellation_state_for_test().0 {
                    assert!(Instant::now() < deadline, "the execution did not start");
                    std::thread::yield_now();
                }
                unsafe { crate::api::SQLCancel(cancelled_raw as SqlHandle) }
            });
            let started = Instant::now();
            let rc = sql_exec_direct_w_safe(cancelled, cancelled_ref, "SELECT 1".to_string());
            let elapsed = started.elapsed();
            assert_eq!(rc, SQL_ERROR);
            assert!(elapsed < BOUND, "{elapsed:?}");
            assert_eq!(canceller.join().unwrap(), SQL_SUCCESS);
            assert_eq!(
                cancelled_ref.inner.lock().unwrap().diag_records[0].sql_state,
                *b"HY008"
            );

            assert_eq!(carrying.join().unwrap(), SQL_SUCCESS);
        });

        assert_eq!(
            unsafe { crate::api::close_cursor::sql_close_cursor(carrier) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
    }

    /// A MARS statement's wait for a session gets what its query timeout has
    /// left after the claim waited for the DBC lock, so it ends at the
    /// execution's deadline: with the lock held for 1.5 of 2 seconds and
    /// admission blocked behind another statement's reset, the claim fails with
    /// HYT00 at about 2.5 seconds rather than 3.5, while a reset that ends
    /// within the timeout admits it. `SQLExecDirectW` reads the statement under
    /// the DBC lock before its clock starts, so the test calls the claim
    /// directly. The statement runs once the reset ends.
    #[test]
    fn mars_session_wait_gets_what_the_dbc_lock_left_of_the_query_timeout() {
        use crate::api::disconnect::sql_disconnect;
        use crate::api::odbc_types::{
            SQL_ATTR_RESET_CONNECTION, SQL_RESET_CONNECTION_YES, SQL_SUCCESS, SqlPointer,
        };
        use crate::api::set_connect_attr::sql_set_connect_attr_w;
        use crate::handles::dbc::DbcHandle;
        use crate::handles::wire::LeaseReturn;
        use crate::test_support::MockServer;
        use mssql_mock_tds::QueryResponse;
        use std::time::{Duration, Instant};

        for (reset_ends, held, fits) in [
            (Duration::from_secs(5), Duration::from_millis(1500), false),
            (Duration::from_millis(800), Duration::from_millis(300), true),
        ] {
            let mock = MockServer::start();
            mock.register_query(
                "SELECT SLOW",
                QueryResponse::select_one().with_delay(reset_ends),
            );
            mock.register_query("SELECT 1", QueryResponse::select_one());
            let mut h = TestHandles::with_env_dbc();
            connect_mars(&h, &mock);
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let carrier = h.alloc_extra_stmt();
            let timed = h.alloc_extra_stmt();
            let timed_ref = unsafe { handle_from_raw::<StmtHandle>(timed) };
            assert_eq!(
                unsafe {
                    sql_set_connect_attr_w(
                        h.dbc,
                        SQL_ATTR_RESET_CONNECTION,
                        SQL_RESET_CONNECTION_YES as usize as SqlPointer,
                        0,
                    )
                },
                SQL_SUCCESS
            );

            std::thread::scope(|scope| {
                let carrier_raw = carrier as usize;
                let carrying = scope.spawn(move || {
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(carrier_raw as SqlHandle) };
                    sql_exec_direct_w_safe(
                        carrier_raw as SqlHandle,
                        stmt,
                        "SELECT SLOW".to_string(),
                    )
                });
                mock.wait_for_mars_resets(1);

                let lock = dbc.inner.lock().unwrap();
                let timed_raw = timed as usize;
                let claiming = scope.spawn(move || {
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(timed_raw as SqlHandle) };
                    let started = Instant::now();
                    let claimed = claim_connection(
                        dbc,
                        stmt,
                        timed_raw as SqlHandle,
                        "SQLExecDirectW",
                        2,
                        started,
                        &mssql_tds::core::CancelHandle::new(),
                    );
                    let elapsed = started.elapsed();
                    let admitted = match claimed {
                        Ok((lease, _)) => dbc.return_lease(lease, LeaseReturn::Release),
                        Err(_) => false,
                    };
                    (admitted, elapsed)
                });
                std::thread::sleep(held);
                drop(lock);
                let (admitted, elapsed) = claiming.join().unwrap();
                if fits {
                    assert!(admitted, "{elapsed:?}");
                    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
                } else {
                    assert!(!admitted, "{elapsed:?}");
                    assert_eq!(
                        timed_ref.inner.lock().unwrap().diag_records[0].sql_state,
                        *b"HYT00"
                    );
                    assert!(
                        (Duration::from_secs(2)..Duration::from_secs(3)).contains(&elapsed),
                        "{elapsed:?}"
                    );
                }
                assert_eq!(carrying.join().unwrap(), SQL_SUCCESS);
            });

            assert_eq!(
                unsafe { crate::api::close_cursor::sql_close_cursor(carrier) },
                SQL_SUCCESS
            );
            assert_eq!(
                sql_exec_direct_w_safe(timed, timed_ref, "SELECT 1".to_string()),
                SQL_SUCCESS
            );
            assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
        }
    }

    /// Every way a MARS statement's execution ends gives its session back: once
    /// its cursor is closed it owns no session, a sibling statement runs, and
    /// the connection resets, which needs every session idle.
    #[test]
    fn mars_statement_exits_give_the_session_back() {
        use crate::api::disconnect::sql_disconnect;
        use crate::api::odbc_types::{
            SQL_ATTR_RESET_CONNECTION, SQL_CLOSE, SQL_ERROR, SQL_RESET_CONNECTION_YES, SQL_SUCCESS,
            SqlPointer,
        };
        use crate::api::set_connect_attr::sql_set_connect_attr_w;
        use crate::handles::dbc::DbcHandle;
        use crate::test_support::MockServer;
        use mssql_mock_tds::{LeadingError, QueryResponse, TerminalError};
        use std::time::{Duration, Instant};

        let mock = MockServer::start();
        mock.register_query(
            "SELECT FAILS",
            QueryResponse::error_only(TerminalError::new(50000, 16, "fails")),
        );
        mock.register_query(
            "SELECT EARLY",
            QueryResponse::select_one().with_leading_error(LeadingError::new(50000, 16, "early")),
        );
        mock.register_query(
            "SELECT SLOW",
            QueryResponse::select_one().with_delay(Duration::from_secs(3)),
        );
        mock.register_query("SELECT 1", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc();
        connect_mars(&h, &mock);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let stmt = h.alloc_extra_stmt();
        let sibling = h.alloc_extra_stmt();
        let stmt_ref = unsafe { handle_from_raw::<StmtHandle>(stmt) };
        let sibling_ref = unsafe { handle_from_raw::<StmtHandle>(sibling) };

        for (exit, sql, timeout, cancel, state) in [
            ("server error", "SELECT FAILS", 0, false, *b"42000"),
            ("error before rows", "SELECT EARLY", 0, false, *b"42000"),
            ("query timeout", "SELECT SLOW", 1, false, *b"HYT00"),
            ("SQLCancel", "SELECT SLOW", 0, true, *b"HY008"),
        ] {
            stmt_ref.inner.lock().unwrap().query_timeout = timeout;
            let rc = std::thread::scope(|scope| {
                if cancel {
                    let raw = stmt as usize;
                    scope.spawn(move || {
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(raw as SqlHandle) };
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while !stmt.cancellation_state_for_test().0 {
                            assert!(Instant::now() < deadline, "the execution did not start");
                            std::thread::yield_now();
                        }
                        unsafe { crate::api::SQLCancel(raw as SqlHandle) }
                    });
                }
                sql_exec_direct_w_safe(stmt, stmt_ref, sql.to_string())
            });
            assert_eq!(rc, SQL_ERROR, "{exit}");
            assert_eq!(
                stmt_ref.inner.lock().unwrap().diag_records[0].sql_state,
                state,
                "{exit}"
            );
            assert_eq!(
                unsafe { crate::api::SQLFreeStmt(stmt, SQL_CLOSE) },
                SQL_SUCCESS,
                "{exit}"
            );
            assert!(
                !dbc.inner.lock().unwrap().wire.owns_statement(stmt),
                "{exit}: the statement still holds a session"
            );
            let run_sibling = |why: &str| {
                assert_eq!(
                    sql_exec_direct_w_safe(sibling, sibling_ref, "SELECT 1".to_string()),
                    SQL_SUCCESS,
                    "{exit}: {why}"
                );
                assert_eq!(
                    unsafe { crate::api::SQLFreeStmt(sibling, SQL_CLOSE) },
                    SQL_SUCCESS,
                    "{exit}: {why}"
                );
            };
            run_sibling("a sibling");
            let reset = unsafe {
                sql_set_connect_attr_w(
                    h.dbc,
                    SQL_ATTR_RESET_CONNECTION,
                    SQL_RESET_CONNECTION_YES as usize as SqlPointer,
                    0,
                )
            };
            assert_eq!(reset, SQL_SUCCESS, "{exit}: no session may be held");
            run_sibling("the request carrying the reset");
        }
        assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
    }

    mod value_binding {
        use super::*;
        use crate::api::bind_param::sql_bind_parameter;
        use crate::api::odbc_types::{
            SQL_C_BINARY, SQL_C_SLONG, SQL_DATA_AT_EXEC, SQL_INTEGER, SQL_NEED_DATA, SQL_NO_DATA,
            SQL_PARAM_INPUT, SQL_PARAM_OUTPUT, SQL_SUCCESS, SQL_VARBINARY, SqlLen, SqlSmallInt,
        };
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::datatypes::column_values::ColumnValues;
        use mssql_tds::query::result::ReturnValue;
        use mssql_tds::test_client_support::{
            ScriptedToken, done_no_more, int_columns, return_value,
            tds_client_from_tokens_capturing,
        };
        use mssql_tds::token::tokenitems::ReturnValueStatus;
        use std::sync::{Arc, Mutex};

        /// Zero-length name, status NONE, INTN(4).
        const UNNAMED_INT_7: [u8; 9] = [0x00, 0x00, 0x26, 0x04, 0x04, 7, 0, 0, 0];
        const UNNAMED_INT_8: [u8; 9] = [0x00, 0x00, 0x26, 0x04, 0x04, 8, 0, 0, 0];
        /// Length byte of a B_VARCHAR `@P` name, then `@P` in UTF-16LE.
        const NAMED_P: [u8; 5] = [0x03, b'@', 0, b'P', 0];

        fn contains(haystack: &[u8], needle: &[u8]) -> bool {
            haystack.windows(needle.len()).any(|w| w == needle)
        }

        fn bind_int(
            stmt: SqlHandle,
            ordinal: u16,
            io_type: SqlSmallInt,
            value: &mut i32,
            length: &mut SqlLen,
        ) {
            assert_eq!(
                unsafe {
                    sql_bind_parameter(
                        stmt,
                        ordinal,
                        io_type,
                        SQL_C_SLONG,
                        SQL_INTEGER,
                        0,
                        0,
                        std::ptr::from_mut(value).cast(),
                        4,
                        length,
                    )
                },
                SQL_SUCCESS
            );
        }

        fn connect(h: &TestHandles, tokens: Vec<ScriptedToken>) -> Arc<Mutex<Vec<u8>>> {
            h.mark_dbc_connected();
            let (client, sent) = tds_client_from_tokens_capturing(tokens);
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            dbc.inner.lock().unwrap().wire.put_client_for_test(client);
            sent
        }

        /// msodbcsql sends `sp_executesql` user values unnamed
        /// (`AddRPCUserParameters`); the declaration keeps `@P1..@Pn`.
        #[test]
        fn exec_direct_sends_parameter_values_unnamed() {
            let h = TestHandles::with_env_dbc_stmt();
            let sent = connect(&h, vec![done_no_more()]);
            let (mut first, mut second) = (7, 8);
            let (mut first_length, mut second_length) = (4, 4);
            bind_int(h.stmt, 1, SQL_PARAM_INPUT, &mut first, &mut first_length);
            bind_int(h.stmt, 2, SQL_PARAM_INPUT, &mut second, &mut second_length);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };

            let ret = sql_exec_direct_w_safe(h.stmt, stmt, "SELECT ?, ?".to_string());

            assert_eq!(ret, SQL_SUCCESS);
            let bytes = sent.lock().unwrap();
            assert!(contains(&bytes, &[0xFF, 0xFF, 10, 0]), "sp_executesql");
            assert!(contains(&bytes, &UNNAMED_INT_7));
            assert!(contains(&bytes, &UNNAMED_INT_8));
            assert!(!contains(&bytes, &NAMED_P));
        }

        /// SQL Server returns an unnamed output with an empty name and its RPC
        /// ordinal (`@stmt` and `@params` are 0 and 1). It must still reach the
        /// application's buffer.
        #[test]
        fn exec_direct_binds_an_unnamed_output_value() {
            let h = TestHandles::with_env_dbc_stmt();
            connect(
                &h,
                vec![
                    return_value(ReturnValue {
                        param_ordinal: 2,
                        param_name: String::new(),
                        value: ColumnValues::Int(73),
                        column_metadata: Box::new(int_columns(1).remove(0)),
                        status: ReturnValueStatus::OutputParam,
                    }),
                    done_no_more(),
                ],
            );
            let (mut output, mut input) = (-1, 7);
            let (mut output_length, mut input_length) = (-1, 4);
            bind_int(h.stmt, 1, SQL_PARAM_OUTPUT, &mut output, &mut output_length);
            bind_int(h.stmt, 2, SQL_PARAM_INPUT, &mut input, &mut input_length);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };

            let ret = sql_exec_direct_w_safe(h.stmt, stmt, "SET ? = ? + 66".to_string());

            assert_eq!(ret, SQL_SUCCESS);
            while unsafe { crate::api::more_results::sql_more_results(h.stmt) } != SQL_NO_DATA {}
            assert_eq!(output, 73);
            assert_eq!(output_length, 4);
        }

        /// Values are sent and declared in bound order, unnamed.
        #[test]
        fn exec_direct_with_data_at_execution_sends_values_unnamed_in_bound_order() {
            let h = TestHandles::with_env_dbc_stmt();
            let sent = connect(&h, vec![done_no_more()]);
            let mut token = 1_i32;
            let mut streamed_length = SQL_DATA_AT_EXEC;
            assert_eq!(
                unsafe {
                    sql_bind_parameter(
                        h.stmt,
                        1,
                        SQL_PARAM_INPUT,
                        SQL_C_BINARY,
                        SQL_VARBINARY,
                        0,
                        0,
                        std::ptr::from_mut(&mut token).cast(),
                        0,
                        &mut streamed_length,
                    )
                },
                SQL_SUCCESS
            );
            let mut second = 7;
            let mut second_length = 4;
            bind_int(h.stmt, 2, SQL_PARAM_INPUT, &mut second, &mut second_length);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };

            let ret = sql_exec_direct_w_safe(h.stmt, stmt, "SELECT ?, ?".to_string());
            assert_eq!(ret, SQL_NEED_DATA);
            let mut value_ptr = std::ptr::null_mut();
            assert_eq!(
                unsafe { crate::api::param_data::sql_param_data(h.stmt, &mut value_ptr) },
                SQL_NEED_DATA
            );
            let mut chunk = [1u8, 2];
            assert_eq!(
                unsafe { crate::api::put_data::sql_put_data(h.stmt, chunk.as_mut_ptr().cast(), 2) },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe { crate::api::param_data::sql_param_data(h.stmt, &mut value_ptr) },
                SQL_SUCCESS
            );

            let bytes = sent.lock().unwrap();
            let position = |needle: &[u8]| bytes.windows(needle.len()).position(|w| w == needle);
            let utf16 = |text: &str| -> Vec<u8> {
                text.encode_utf16().flat_map(u16::to_le_bytes).collect()
            };
            let first = position(&utf16("@P1 ")).expect("@P1 declared");
            let second = position(&utf16(",@P2 int")).expect("@P2 declared");
            assert!(first < second, "declared in bound order");
            let streamed =
                position(&[0x00, 0x00, 0xA5, 0xFF, 0xFF]).expect("unnamed streamed header");
            let value = position(&UNNAMED_INT_7).expect("unnamed @P2 value");
            assert!(streamed < value, "sent in bound order");
            assert!(!contains(&bytes, &NAMED_P));
        }
    }
}
