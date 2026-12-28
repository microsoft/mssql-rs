// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of `SQLParamData` — advances the data-at-execution streaming
//! protocol.
//!
//! # ODBC data-at-execution protocol
//!
//! ```text
//!   SQLExecute         → SQL_NEED_DATA     (DAE params detected, streaming started)
//!   SQLParamData(&p1)  → SQL_NEED_DATA     (p1 = ParameterValuePtr for param 1)
//!   SQLPutData(…)      → SQL_SUCCESS       (supply zero or more chunks)
//!   SQLParamData(&p2)  → SQL_NEED_DATA     (closes param 1, p2 = ParameterValuePtr for param 2)
//!   SQLPutData(…)      → SQL_SUCCESS
//!   SQLParamData(…)    → SQL_SUCCESS / … (closes last param; returns statement result)
//! ```
//!
//! `SQLParamData` is both the "what parameter needs data" query and the
//! "I'm done with the current parameter, advance" signal.  The first call after
//! `SQLExecute` just delivers the pointer; every subsequent call closes the
//! current parameter on the wire and either opens the next or completes the
//! execution.
//!
//! Each parameter requires at least one `SQLPutData` call before the
//! `SQLParamData` that closes it; closing a parameter that received none is a
//! sequence error (`HY010`). An empty — as opposed to NULL — value is supplied
//! with a non-null pointer and a length of zero.

use tracing::{debug, error};

use mssql_tds::connection::tds_client::{ExecuteOptions, StreamedParamStatus};
use mssql_tds::message::parameters::rpc_parameters::RpcParameter;

use super::exec_common::{
    abort_dae_with_diag, clear_exec_started, fail_with_tds, finish_execute_with_param_warning,
    rebuild_deferred_params, return_client_idle,
};
use super::sqlstate::*;
use super::util::write_if_some;
use crate::api::odbc_types::{
    SQL_C_WCHAR, SQL_ERROR, SQL_INVALID_HANDLE, SQL_NEED_DATA, SQL_STILL_EXECUTING, SQL_SUCCESS,
    SQL_SUCCESS_WITH_INFO, SqlHandle, SqlInteger, SqlPointer, SqlReturn,
};
use crate::conversion::error::{ConvError, ConvOk};
use crate::conversion::param_convert::{ParamBuildError, incomplete_utf16_tail};
use crate::error::free_errors;
use crate::handles::stmt::{DaeState, DaeTarget, STMT_STATE_EXEC_STARTED};
use crate::handles::{HandleType, StmtHandle, handle_from_raw};
/// Advances the data-at-execution parameter protocol.
///
/// `value_ptr_ptr`, when non-null, receives the `ParameterValuePtr` that was
/// supplied to `SQLBindParameter` for the parameter currently awaiting data.
/// Applications use this token to identify which buffer to stream.
///
/// # Safety
/// - `statement_handle` must be a valid `STMT` handle allocated by
///   `SQLAllocHandle`.
/// - `value_ptr_ptr`, if non-null, must be a writable `SqlPointer`.
pub(crate) unsafe fn sql_param_data(
    statement_handle: SqlHandle,
    value_ptr_ptr: *mut SqlPointer,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLParamData",
        statement_handle,
        debug!(?statement_handle, ?value_ptr_ptr, "SQLParamData called"),
        unsafe { sql_param_data_impl(statement_handle, value_ptr_ptr) }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`.
/// `value_ptr_ptr`, when non-null, must be writable for one `SqlPointer`.
unsafe fn sql_param_data_impl(
    statement_handle: SqlHandle,
    value_ptr_ptr: *mut SqlPointer,
) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLParamData: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(
        stmt.object_type,
        HandleType::Stmt,
        "SQLParamData: handle is not a STMT"
    );

    sql_param_data_safe(statement_handle, stmt, value_ptr_ptr)
}

fn sql_param_data_safe(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    value_ptr_ptr: *mut SqlPointer,
) -> SqlReturn {
    let operation = match stmt.begin_operation() {
        Ok(operation) => operation,
        Err(rc) => return rc,
    };
    let rc = sql_param_data_operation(statement_handle, stmt, value_ptr_ptr);
    finish_param_data(operation, stmt, statement_handle, rc)
}

/// Posts the odd-length `SQL_C_WCHAR` warnings while this call still holds the
/// statement, so a queued call can neither clear the noted values first nor
/// read a partial record list, then ends the call.
fn finish_param_data(
    operation: crate::handles::stmt::StatementOperation<'_>,
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    rc: SqlReturn,
) -> SqlReturn {
    let rc = post_odd_wide_input_warnings(stmt, rc);
    super::exec_common::finish_operation_retracting(operation, stmt, statement_handle, rc, || {
        if let Ok(mut state) = stmt.inner.lock() {
            retract_odd_wide_input(&mut state);
        }
    })
}

/// The parameter number of the value being closed, when it is `SQL_C_WCHAR`
/// input with an odd byte total, judged like msodbcsql's `NoteOddWideInput` by
/// what the application supplied, however the pieces were split.
fn odd_wide_parameter(dae: &DaeState) -> Option<SqlInteger> {
    let param = dae.current_param()?;
    if param.target != DaeTarget::Parameter
        || param.binding.c_type != SQL_C_WCHAR
        || dae.progress.is_null
        || dae.progress.bytes_sent.is_multiple_of(2)
    {
        return None;
    }
    SqlInteger::try_from(param.bound_index + 1).ok()
}

/// Posts the odd-length `SQL_C_WCHAR` warnings when the call that runs the
/// statement returns, as msodbcsql's `PostOddWideInput` does: a call still
/// needing data or still executing keeps them, a failed one reports only its
/// errors, and only `SQL_SUCCESS` becomes `SQL_SUCCESS_WITH_INFO`.
fn post_odd_wide_input_warnings(stmt: &StmtHandle, rc: SqlReturn) -> SqlReturn {
    if matches!(rc, SQL_NEED_DATA | SQL_STILL_EXECUTING | SQL_INVALID_HANDLE) {
        return rc;
    }
    let Ok(mut state) = stmt.inner.lock() else {
        error!("SQLParamData: stmt mutex poisoned posting odd-length SQL_C_WCHAR warnings");
        return SQL_ERROR;
    };
    if state.odd_wide_params.is_empty() {
        return rc;
    }
    let parameters = std::mem::take(&mut state.odd_wide_params);
    if rc == SQL_ERROR {
        return rc;
    }
    // Data-at-execution is refused for a parameter array, so the value is in row 1.
    for parameter in parameters {
        post_odd_wide_input(&mut state, 1, parameter);
    }
    if rc == SQL_SUCCESS {
        SQL_SUCCESS_WITH_INFO
    } else {
        rc
    }
}

fn collect_bound_tvp_cells(
    dae: &mut crate::handles::stmt::DaeState,
) -> Result<(), super::exec_common::ParamRowBuildError> {
    use crate::conversion::param_convert::{
        ParamBuildError, bound_tvp_cell_to_value, data_at_exec_indicator,
    };
    use crate::handles::stmt::BufferedTvpCell;
    loop {
        match dae.current_param().map(|param| param.target) {
            Some(DaeTarget::TvpRowControl {
                tvp_index,
                row_index,
            }) if dae
                .tvp_batches
                .get(&tvp_index)
                .is_some_and(|(_, batch_end)| row_index < *batch_end) =>
            {
                dae.advance();
                continue;
            }
            Some(DaeTarget::TvpCell { .. }) => {}
            _ => return Ok(()),
        }
        let Some(DaeTarget::TvpCell {
            tvp_index,
            row_index,
            column_index,
        }) = dae.current_param().map(|param| param.target)
        else {
            return Ok(());
        };
        let row_error = |source| super::exec_common::ParamRowBuildError::Conversion {
            parameter: tvp_index + 1,
            source,
        };
        dae.position_current_tvp_cell()
            .map_err(|()| row_error(ParamBuildError::InvalidBufferLength))?;
        let Some(param) = dae.current_param() else {
            return Err(row_error(ParamBuildError::InvalidBufferLength));
        };
        let is_null = !param.binding.strlen_or_ind_ptr.is_null()
            && unsafe {
                param.binding.strlen_or_ind_ptr.read_unaligned()
                    == crate::api::odbc_types::SQL_NULL_DATA
            };
        if !is_null && let Some(indicator) = unsafe { data_at_exec_indicator(&param.binding) } {
            if let Some(param) = dae.current_param_mut() {
                param.expected_len = super::exec_common::dae_expected_length(indicator);
            }
            return Ok(());
        }
        // Bound cell buffers remain application-owned throughout Need Data.
        let value = unsafe { bound_tvp_cell_to_value(&param.binding, param.client_encoding) }
            .map_err(|error| {
                row_error(ParamBuildError::TvpCellConversion {
                    row: row_index,
                    column: column_index,
                    diagnostic: error.diag(),
                })
            })?;
        dae.tvp_cells.push(BufferedTvpCell {
            tvp_index,
            row_index,
            column_index,
            bytes: Vec::new(),
            is_null: false,
            value: Some(value),
        });
        dae.advance();
    }
}

/// Buffered text is converted from its original bytes at close. Check any
/// incomplete character against the encoded byte limit without consuming it
/// before this call has claimed the parameter.
fn buffered_tail_error(dae: &DaeState) -> Option<DiagMsg> {
    if dae.progress.carry.is_empty() || !dae.current_collects() {
        return None;
    }
    let param = dae.current_param()?;
    let limit = param
        .length_limit
        .filter(|limit| limit.requires_encoded_input())?;
    let tail = param.transcode?.finish(&dae.progress.carry);
    limit
        .fit(&tail.bytes, dae.progress.retained_units)
        .err()
        .map(|error| error.diag())
}

fn sql_param_data_operation(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    value_ptr_ptr: *mut SqlPointer,
) -> SqlReturn {
    let dbc = stmt.parent_dbc();

    // ── Validate state ──────────────────────────────────────────────────────
    // The first call has no open parameter to close: it opens parameter 0 and
    // hands the application its token. Every later call closes the parameter
    // the cursor is on before advancing.
    let (is_first_call, streaming_first, current_ptr, cell_error) = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLParamData: stmt mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut stmt_state);

        if !stmt_state.needs_data() {
            error!("SQLParamData: called without an active data-at-execution sequence (HY010)");
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return SQL_ERROR;
        }

        let Some(dae) = stmt_state.dae.as_mut() else {
            // Unreachable while `needs_data()` implies an open sequence, but this
            // runs behind an FFI boundary: a panic here would unwind into the
            // application and poison the statement mutex. Report it instead.
            error!("SQLParamData: DAE sequence missing despite needs_data (HY010)");
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return SQL_ERROR;
        };
        let first = dae.cursor.is_none();
        let streaming_first = first && !dae.deferred;
        let cell_error = if streaming_first {
            // The RPC is already open: bound TVP cells are written, not kept.
            dae.advance();
            None
        } else if first {
            let cells = dae
                .params()
                .iter()
                .filter(|param| matches!(param.target, DaeTarget::TvpCell { .. }))
                .count();
            if dae.tvp_cells.try_reserve_exact(cells).is_err() {
                Some(super::exec_common::ParamRowBuildError::Conversion {
                    parameter: dae
                        .params()
                        .iter()
                        .find_map(|param| match param.target {
                            DaeTarget::TvpCell { tvp_index, .. } => Some(tvp_index + 1),
                            _ => None,
                        })
                        .unwrap_or(1),
                    source: crate::conversion::param_convert::ParamBuildError::MemoryAllocation,
                })
            } else {
                dae.advance();
                collect_bound_tvp_cells(dae).err()
            }
        } else {
            None
        };
        (
            first,
            streaming_first,
            stmt_state.dae_current_value_ptr(),
            cell_error,
        )
    };

    if let Some(error) = cell_error {
        let rc = abort_dae_with_diag(dbc, stmt, statement_handle, error.diag());
        if let Ok(mut state) = stmt.inner.lock() {
            free_errors(&mut state);
            super::exec_common::post_param_row_build_error(&mut state, &error, 0);
        }
        return rc;
    }

    if streaming_first {
        return super::dae_tvp::drive_streaming(
            dbc,
            stmt,
            statement_handle,
            value_ptr_ptr,
            Vec::new(),
        );
    }

    // Write the current parameter's application token to *value_ptr_ptr.
    unsafe { write_if_some(value_ptr_ptr, current_ptr) };

    if is_first_call {
        // First SQLParamData: just deliver the pointer and wait for SQLPutData.
        return SQL_NEED_DATA;
    }

    let close_error = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLParamData: stmt mutex poisoned validating current DAE parameter");
            return SQL_ERROR;
        };
        let Some(dae) = stmt_state.dae.as_ref() else {
            error!("SQLParamData: DAE sequence vanished between locks");
            return SQL_ERROR;
        };

        let close_error = if !dae.progress.put_data_called {
            Some(ERR_FUNCTION_SEQUENCE)
        } else if !dae.progress.is_null {
            let encoded_tail_error = dae
                .current_param()
                .filter(|param| {
                    param.binding.sql_type == crate::api::odbc_types::SQL_SS_JSON
                        && param.target == DaeTarget::Parameter
                        && param.binding.c_type == crate::api::odbc_types::SQL_C_CHAR
                        && !param.client_encoding.is_utf8()
                        && param.is_buffered()
                })
                .and_then(|param| {
                    match param
                        .client_encoding
                        .prefix_len(&dae.progress.buffer, dae.progress.buffer.len())
                    {
                        Ok(length) if length == dae.progress.buffer.len() => None,
                        Ok(_) | Err(ConvError::InvalidCharacterValue) => {
                            Some(ERR_DAE_LENGTH_MISMATCH)
                        }
                        Err(error) => Some(ParamBuildError::Value(error).diag()),
                    }
                });
            if dae.current_param().is_some_and(|param| {
                param.binding.sql_type == crate::api::odbc_types::SQL_SS_JSON
                    && param.target == DaeTarget::Parameter
                    && (!dae.progress.carry.is_empty()
                        || (dae.deferred
                            && param.binding.c_type == crate::api::odbc_types::SQL_C_WCHAR
                            && incomplete_utf16_tail(&dae.progress.buffer) != 0))
            }) {
                Some(ERR_DAE_LENGTH_MISMATCH)
            } else {
                encoded_tail_error.or_else(|| {
                    match dae.current_param().and_then(|param| param.expected_len) {
                        Some(expected) if expected != dae.progress.bytes_sent => {
                            Some(ERR_DAE_LENGTH_MISMATCH)
                        }
                        _ => buffered_tail_error(dae),
                    }
                })
            }
        } else {
            None
        };
        if let Some(parameter) = odd_wide_parameter(dae) {
            stmt_state.odd_wide_params.push(parameter);
        }
        close_error
    };

    if let Some(diag) = close_error {
        error!("SQLParamData: current DAE parameter failed close-time validation");
        return abort_dae_with_diag(dbc, stmt, statement_handle, diag);
    }

    // ── Deferred sequence: no request is open ───────────────────────────────
    // The parameter closes into its buffer rather than onto the wire, and the
    // execute runs once the last one is in (AB#47590).
    let is_deferred = {
        let Ok(stmt_state) = stmt.inner.lock() else {
            error!("SQLParamData: stmt mutex poisoned checking deferred mode");
            return SQL_ERROR;
        };
        stmt_state.dae.as_ref().is_some_and(|dae| dae.deferred)
    };
    if is_deferred {
        let (has_more, buffered_phase_done, next_ptr, cell_error) = {
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLParamData: stmt mutex poisoned closing a buffered parameter");
                return SQL_ERROR;
            };
            // The close validation above ran under its own lock and released it,
            // so two concurrent calls can both reach here having judged the same
            // parameter complete. Checking the client out claims the sequence
            // for this call, exactly as the streamed path below does: the loser
            // gets `None` and fails, rather than recording an empty value for
            // the next parameter and advancing past input the application never
            // supplied. Returned immediately -- nothing here does I/O -- so the
            // window is only as wide as the capture itself.
            let client = match stmt_state
                .dae
                .as_mut()
                .and_then(|dae| dae.checkout_client())
            {
                Some(client) => client,
                None => {
                    error!("SQLParamData: DAE sequence is already being closed by another call");
                    post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                    return SQL_ERROR;
                }
            };
            let Some(dae) = stmt_state.dae.as_mut() else {
                error!("SQLParamData: DAE sequence vanished closing a buffered parameter");
                return SQL_ERROR;
            };
            let Some((bound_index, target)) = dae
                .current_param()
                .map(|param| (param.bound_index, param.target))
            else {
                error!("SQLParamData: no open parameter to close");
                dae.return_client(client);
                return SQL_ERROR;
            };
            // A trailing partial SQL_C_WCHAR unit is deliberately omitted here;
            // close-time conversion floors odd byte counts just like the
            // materialized path.
            let bytes = std::mem::take(&mut dae.progress.buffer);
            let is_null = dae.progress.is_null;
            match target {
                DaeTarget::Parameter => {
                    dae.buffered.push((bound_index, bytes, is_null));
                    dae.advance();
                }
                DaeTarget::TvpCell {
                    tvp_index,
                    row_index,
                    column_index,
                } => {
                    dae.tvp_cells.push(crate::handles::stmt::BufferedTvpCell {
                        tvp_index,
                        row_index,
                        column_index,
                        bytes,
                        is_null,
                        value: None,
                    });
                    dae.advance();
                }
                DaeTarget::TvpRowControl { .. } => {
                    if let Err(problem) = dae.close_tvp_row_control() {
                        error!("SQLParamData: {problem}");
                        dae.return_client(client);
                        return SQL_ERROR;
                    }
                }
            }
            // Decided before collecting bound TVP cells: when every remaining
            // token streams, those cells belong on the wire, not in the buffer.
            let mut buffered_done = dae.buffered_phase_complete();
            let cell_error = if buffered_done {
                None
            } else {
                let error = collect_bound_tvp_cells(dae).err();
                buffered_done = error.is_none() && dae.buffered_phase_complete();
                error
            };
            let has_more = dae.current_param().is_some();
            dae.return_client(client);
            (
                has_more,
                buffered_done,
                stmt_state.dae_current_value_ptr(),
                cell_error,
            )
        };

        if let Some(error) = cell_error {
            let rc = abort_dae_with_diag(dbc, stmt, statement_handle, error.diag());
            if let Ok(mut state) = stmt.inner.lock() {
                free_errors(&mut state);
                super::exec_common::post_param_row_build_error(&mut state, &error, 0);
            }
            return rc;
        }
        // Every remaining parameter streams, so the collected values are
        // complete and the RPC can be opened now. The rest of the sequence goes
        // onto the wire as it arrives instead of being collected whole, which is
        // the whole point of data-at-execution for a LOB.
        if buffered_phase_done {
            if let Some(rc) = open_deferred_rpc(dbc, stmt, statement_handle) {
                return rc;
            }
            return super::dae_tvp::drive_streaming(
                dbc,
                stmt,
                statement_handle,
                value_ptr_ptr,
                Vec::new(),
            );
        }

        // More parameters to collect: hand back the next token.
        if has_more {
            unsafe { write_if_some(value_ptr_ptr, next_ptr) };
            return SQL_NEED_DATA;
        }
        return run_deferred_execute(dbc, stmt, statement_handle);
    }

    // ── Streaming: the RPC is open ──────────────────────────────────────────
    // A TVP row count or a collected cell closes without a chunk tail; a
    // streamed TVP cell closes inside its still-open table.
    let streamed_cell = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLParamData: stmt mutex poisoned reading the open parameter");
            return SQL_ERROR;
        };
        if let Some(dae) = stmt_state.dae.as_mut()
            && dae.streaming_buffered
            && let Some(param) = dae
                .current_param()
                .filter(|param| param.target == DaeTarget::Parameter && param.is_buffered())
        {
            let param = param.clone();
            let Some(client) = dae.checkout_client() else {
                error!("SQLParamData: DAE client is unavailable at buffered stream boundary");
                post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                return SQL_ERROR;
            };
            let data = (!dae.progress.is_null).then(|| std::mem::take(&mut dae.progress.buffer));
            drop(stmt_state);
            return close_interleaved_buffered_param(
                dbc,
                stmt,
                statement_handle,
                value_ptr_ptr,
                client,
                &param,
                data.as_deref(),
            );
        }
        match stmt_state
            .dae
            .as_ref()
            .and_then(|dae| dae.current_param())
            .map(|param| (param.target, param.collects()))
        {
            Some((DaeTarget::TvpRowControl { .. }, _)) => {
                drop(stmt_state);
                return super::dae_tvp::close_row_control(
                    dbc,
                    stmt,
                    statement_handle,
                    value_ptr_ptr,
                );
            }
            Some((DaeTarget::TvpCell { .. }, true)) => {
                drop(stmt_state);
                return super::dae_tvp::close_collected_cell(
                    dbc,
                    stmt,
                    statement_handle,
                    value_ptr_ptr,
                );
            }
            Some((DaeTarget::TvpCell { .. }, false)) => true,
            _ => false,
        }
    };

    // Take the TDS client out of stmt_state while we do I/O.
    let (mut client, trailing) = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLParamData: stmt mutex poisoned taking dae_client");
            return SQL_ERROR;
        };
        let client = match stmt_state
            .dae
            .as_mut()
            .and_then(|dae| dae.checkout_client())
        {
            Some(client) => client,
            None => {
                error!("SQLParamData: DAE client is unavailable — internal state corruption");
                post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                return SQL_ERROR;
            }
        };
        // A value that ended part-way through a character leaves bytes in the
        // carry that no further chunk will complete. A transcoder's carry is
        // flushed before the terminator, so it reaches the wire lossily rather
        // than vanishing.
        //
        // `unit_carry` can only hold the first byte of a `SQL_C_WCHAR` code
        // unit. A transcoded value hands it to the transcoder's close, or the
        // tail character is silently lost. An untranscoded one is already in
        // the wire's unit, so the byte is dropped: msodbcsql sends only whole
        // code units (measured on 18.7.1.1), and SQL Server rejects an
        // odd-length `nvarchar` stream with 8028.
        let mut trailing = stmt_state
            .dae
            .as_mut()
            .map(|dae| {
                let pending = std::mem::take(&mut dae.progress.unit_carry);
                match dae.current_param().and_then(|p| p.transcode) {
                    Some(transcode) => {
                        let mut carry = std::mem::take(&mut dae.progress.carry);
                        carry.extend_from_slice(&pending);
                        let out = transcode.finish(&carry);
                        (out.bytes, out.had_loss)
                    }
                    None => {
                        debug_assert!(pending.len() < 2, "only a partial code unit is carried");
                        if !pending.is_empty() {
                            debug!("SQLParamData: dropping the incomplete last wide code unit");
                        }
                        (Vec::new(), false)
                    }
                }
            })
            .unwrap_or_default();

        if let Some(dae) = stmt_state.dae.as_mut()
            && let Some(limit) = dae
                .current_param()
                .and_then(|param| param.length_limit)
                .filter(|limit| limit.requires_encoded_input())
        {
            let mut no_carry = Vec::new();
            match limit.fit_chunk(&mut no_carry, &trailing.0, dae.progress.retained_units) {
                Ok((kept, consumed)) => {
                    trailing.0 = kept;
                    dae.progress.retained_units =
                        dae.progress.retained_units.saturating_add(consumed);
                }
                Err(error) => {
                    if let Some(dae) = stmt_state.dae.as_mut() {
                        dae.return_client(client);
                    }
                    drop(stmt_state);
                    return abort_dae_with_diag(dbc, stmt, statement_handle, error.diag());
                }
            }
        }

        (client, trailing)
    };
    let (trailing, tail_had_loss) = trailing;

    // As in `SQLPutData`: recorded on the connection and reported when the
    // statement completes, not from this call.
    if tail_had_loss {
        client.note_code_page_conversion_loss();
    }

    if !trailing.is_empty()
        && let Err(e) = dbc.runtime.block_on(client.write_streamed_chunk(&trailing))
    {
        error!(%e, "SQLParamData: flushing the transcoder tail failed");
        if let Ok(mut stmt_state) = stmt.inner.lock() {
            let parked = stmt_state.take_dae();
            debug_assert!(parked.is_none(), "the client is checked out by this call");
            stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
        }
        return fail_with_tds(dbc, stmt, statement_handle, client, &e);
    }

    if streamed_cell {
        return super::dae_tvp::close_streamed_cell(
            dbc,
            stmt,
            statement_handle,
            value_ptr_ptr,
            client,
        );
    }

    match end_open_param(dbc, stmt, statement_handle, client, true, None) {
        CloseOutcome::NextOpen => {
            super::dae_tvp::drive_streaming(dbc, stmt, statement_handle, value_ptr_ptr, Vec::new())
        }
        CloseOutcome::Finished(rc) => rc,
    }
}

/// What closing the streamed parameter open on the wire left behind.
pub(super) enum CloseOutcome {
    /// Another streamed parameter is open and the client is parked back on
    /// the sequence.
    NextOpen,
    /// The call ends with this code: the request completed, or failed and the
    /// sequence was torn down.
    Finished(SqlReturn),
}

fn close_interleaved_buffered_param(
    dbc: &crate::handles::DbcHandle,
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    value_ptr_ptr: *mut SqlPointer,
    mut client: crate::handles::wire::WireLease,
    param: &crate::handles::stmt::DaeParam,
    data: Option<&[u8]>,
) -> SqlReturn {
    let converted = crate::conversion::param_convert::buffered_dae_to_rpc_encoded(
        Some(super::exec_common::parameter_name(param.bound_index)),
        &param.binding,
        param.udt_names.as_deref(),
        data.unwrap_or_default(),
        data.is_none(),
        param.long_as_max,
        param.client_encoding,
    );
    let converted = match converted {
        Ok(converted) => converted,
        Err(source) => {
            let error = super::exec_common::ParamRowBuildError::Conversion {
                parameter: param.bound_index + 1,
                source,
            };
            dbc.runtime.block_on(client.cancel_streamed_write());
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                let parked = stmt_state.take_dae();
                debug_assert!(parked.is_none(), "the client is checked out by this call");
                stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
                free_errors(&mut stmt_state);
                super::exec_common::post_param_row_build_error(&mut stmt_state, &error, 0);
            } else {
                error!("SQLParamData: stmt mutex poisoned reporting buffered conversion failure");
            }
            return_client_idle(dbc, statement_handle, client);
            return SQL_ERROR;
        }
    };

    match end_open_param(dbc, stmt, statement_handle, client, true, Some(converted)) {
        CloseOutcome::NextOpen => {
            super::dae_tvp::drive_streaming(dbc, stmt, statement_handle, value_ptr_ptr, Vec::new())
        }
        CloseOutcome::Finished(rc) => rc,
    }
}

/// Closes the streamed parameter the open RPC is writing, using the checked-out
/// `client`, and writes the values up to the next streamed one. When another
/// opens, the client goes back on the sequence and `advance` moves the cursor
/// in the same critical section; otherwise the execution completes or fails.
pub(super) fn end_open_param(
    dbc: &crate::handles::DbcHandle,
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    mut client: crate::handles::wire::WireLease,
    advance: bool,
    converted: Option<(RpcParameter, ConvOk)>,
) -> CloseOutcome {
    let (mut prepared, mut orphaned) = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLParamData: stmt mutex poisoned taking the streamed plan");
            dbc.runtime.block_on(client.cancel_streamed_write());
            return_client_idle(dbc, statement_handle, client);
            return CloseOutcome::Finished(SQL_ERROR);
        };
        let Some(dae) = stmt_state.dae.as_mut() else {
            error!("SQLParamData: DAE sequence vanished before closing the parameter");
            drop(stmt_state);
            dbc.runtime.block_on(client.cancel_streamed_write());
            return_client_idle(dbc, statement_handle, client);
            return CloseOutcome::Finished(SQL_ERROR);
        };
        if let Some((_, outcome)) = &converted {
            dae.fractional_truncated |= *outcome == ConvOk::Truncated;
        }
        (dae.take_prepared(), dae.take_orphaned())
    };
    let pending = super::ird::clear_for_send(stmt, &client);
    let end_result = match (prepared.as_mut(), converted) {
        (Some(plan), None) => dbc
            .runtime
            .block_on(client.end_execute_prepared_param(&mut plan.stmt, &mut orphaned)),
        (None, Some((value, _))) => dbc
            .runtime
            .block_on(client.end_streamed_param_with_deferred_value(value)),
        (None, None) => dbc.runtime.block_on(client.end_streamed_param()),
        (Some(plan), Some((value, _))) => {
            dbc.runtime
                .block_on(client.end_execute_prepared_param_with_deferred_value(
                    &mut plan.stmt,
                    &mut orphaned,
                    value,
                ))
        }
    };
    // The send may have completed even when its response failed. Restore the
    // updated ownership before either completion or error tears down DAE.
    {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLParamData: stmt mutex poisoned restoring the streamed plan");
            return_client_idle(dbc, statement_handle, client);
            return CloseOutcome::Finished(SQL_ERROR);
        };
        let Some(dae) = stmt_state.dae.as_mut() else {
            error!("SQLParamData: DAE sequence vanished after closing the parameter");
            stmt_state.prepared = prepared;
            stmt_state.pending_unprepare = orphaned;
            drop(stmt_state);
            return_client_idle(dbc, statement_handle, client);
            return CloseOutcome::Finished(SQL_ERROR);
        };
        dae.restore_plan(prepared, orphaned);
    }

    match end_result {
        Ok(StreamedParamStatus::NeedData { param_name: _ }) => {
            // Another parameter follows, so the request is still incomplete.
            pending.restore(stmt);
            let mut stmt_state = match stmt.inner.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    error!("SQLParamData: stmt mutex poisoned advancing DAE index");
                    // The RPC is still open on the next parameter and the
                    // statement can no longer hold the client. Discard the
                    // half-written request before the client goes back to the
                    // idle pool, or the next command on it fails as already
                    // executing.
                    dbc.runtime.block_on(client.cancel_streamed_write());
                    return_client_idle(dbc, statement_handle, client);
                    return CloseOutcome::Finished(SQL_ERROR);
                }
            };
            match stmt_state.dae.as_mut() {
                Some(dae) => {
                    dae.return_client(client);
                    if advance {
                        dae.advance();
                    }
                    CloseOutcome::NextOpen
                }
                None => {
                    // Drop the STMT guard before touching the DBC lock in
                    // `return_client_idle`: `SQLFreeHandle(SQL_HANDLE_DESC)`
                    // locks DBC then STMT (to reset any statement whose active
                    // ARD/APD is the freed descriptor), so holding STMT across a
                    // DBC-lock call here would be the reverse order and risk an
                    // ABBA deadlock against it.
                    drop(stmt_state);
                    error!("SQLParamData: DAE sequence vanished while advancing");
                    dbc.runtime.block_on(client.cancel_streamed_write());
                    return_client_idle(dbc, statement_handle, client);
                    CloseOutcome::Finished(SQL_ERROR)
                }
            }
        }

        Ok(StreamedParamStatus::Complete(_)) => {
            // All DAE parameters are done.  `take_dae` recovers the prepared
            // plan and orphan in the same critical section that ends the
            // sequence: a statement observed between the two would look idle
            // but unprepared, and a concurrent SQLExecute would report 07002
            // instead of re-running the plan. `SQLExecDirect` parks no plan, so
            // a `None` plan is legitimate there.
            let fractional_truncated = {
                let Ok(mut stmt_state) = stmt.inner.lock() else {
                    error!("SQLParamData: stmt mutex poisoned on completion");
                    return_client_idle(dbc, statement_handle, client);
                    return CloseOutcome::Finished(SQL_ERROR);
                };
                debug_assert!(
                    stmt_state.dae.is_some(),
                    "SQLParamData: DAE sequence vanished before completion"
                );
                let fractional_truncated = stmt_state
                    .dae
                    .as_ref()
                    .is_some_and(|dae| dae.fractional_truncated);
                let parked = stmt_state.take_dae();
                debug_assert!(parked.is_none(), "the client is checked out by this call");
                stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
                fractional_truncated
            };

            CloseOutcome::Finished(finish_execute_with_param_warning(
                dbc,
                stmt,
                statement_handle,
                client,
                "SQLParamData",
                fractional_truncated,
            ))
        }

        Err(e) => {
            error!(%e, "SQLParamData: end_streamed_param failed");
            // The streaming was aborted by the TDS layer; abort_streamed_write
            // was already called internally.  Clean up ODBC state and return
            // the client idle.
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                let parked = stmt_state.take_dae();
                debug_assert!(parked.is_none(), "the client is checked out by this call");
                stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
            }
            CloseOutcome::Finished(fail_with_tds(dbc, stmt, statement_handle, client, &e))
        }
    }
}

/// Opens the RPC for a deferred sequence whose buffered parameters are all
/// collected, so the streamed ones that remain go onto the wire as their chunks
/// arrive.
///
/// Returns `Some(rc)` only on failure; success leaves the sequence open with its
/// cursor untouched, so the caller hands back the next parameter's token exactly
/// as it would have.
///
/// Without this the whole sequence stays deferred and every parameter is
/// collected whole, so one fixed-width value alongside a `varbinary(max)` would
/// cost memory proportional to the LOB — the opposite of what data-at-execution
/// is for (AB#47590).
fn open_deferred_rpc(
    dbc: &crate::handles::DbcHandle,
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
) -> Option<SqlReturn> {
    let cancel_handle = match stmt.execution_cancel() {
        Ok(handle) => handle,
        Err(rc) => return Some(rc),
    };
    let taken = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLParamData: stmt mutex poisoned opening the deferred RPC");
            return Some(SQL_ERROR);
        };
        let Some(dae) = stmt_state.dae.as_mut() else {
            error!("SQLParamData: DAE sequence vanished opening the deferred RPC");
            return Some(SQL_ERROR);
        };
        let collected = std::mem::take(&mut dae.buffered);
        let mut tvp_cells = std::mem::take(&mut dae.tvp_cells);
        let tvp_row_counts = std::mem::take(&mut dae.tvp_row_counts);
        let dae_params = dae.params().to_vec();
        // Tables whose tokens are still ahead stream into the RPC opened here.
        let streamed_tvps: std::collections::BTreeSet<usize> = dae
            .cursor
            .and_then(|cursor| dae_params.get(cursor..))
            .into_iter()
            .flatten()
            .filter_map(|param| match param.target {
                DaeTarget::TvpRowControl { tvp_index, .. }
                | DaeTarget::TvpCell { tvp_index, .. } => Some(tvp_index),
                DaeTarget::Parameter => None,
            })
            .collect();
        debug_assert!(
            tvp_cells
                .iter()
                .all(|cell| !streamed_tvps.contains(&cell.tvp_index)),
            "a table is either collected or streamed, never split"
        );
        let prebuilt = std::mem::take(&mut dae.prebuilt);
        let sql = dae.sql.take();
        let timeout_secs = dae.timeout_secs;
        let prepared = dae.take_prepared();
        let orphaned = dae.take_orphaned();
        let Some(client) = dae.checkout_client() else {
            error!("SQLParamData: DAE sequence has no client to open its RPC on");
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return Some(SQL_ERROR);
        };
        let vector_dimensions = std::mem::take(&mut dae.vector_dimensions);

        let (params, fractional_truncated) = match rebuild_deferred_params(
            &mut stmt_state,
            prebuilt,
            &collected,
            &dae_params,
            &mut tvp_cells,
            &tvp_row_counts,
            &streamed_tvps,
            "SQLParamData",
        ) {
            Ok(params) => params,
            Err(rc) => {
                // Nothing was sent, so the statement goes back to being merely
                // prepared rather than needing a cancel.
                //
                // The client this call checked out is returned explicitly:
                // `take_dae` cannot produce it, because the checkout already
                // removed it from the sequence. Binding its `None` over this
                // one would drop the connection's only client and leave the DBC
                // permanently busy.
                let parked = stmt_state.take_dae();
                debug_assert!(parked.is_none(), "the client is checked out by this call");
                stmt_state.prepared = prepared;
                stmt_state.pending_unprepare = orphaned;
                stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
                drop(stmt_state);
                vector_dimensions.restore_if_unsent(stmt, &client);
                return_client_idle(dbc, statement_handle, client);
                return Some(rc);
            }
        };
        (
            client,
            params,
            prepared,
            orphaned,
            sql,
            timeout_secs,
            fractional_truncated,
            vector_dimensions,
        )
    };

    let (
        mut client,
        params,
        mut prepared,
        mut orphaned,
        sql,
        timeout_secs,
        fractional_truncated,
        vector_dimensions,
    ) = taken;
    let collation = client.get_collation();
    let options = ExecuteOptions::new()
        .timeout_secs(timeout_secs)
        .cancel(&cancel_handle);

    let begin_result = match (prepared.as_mut(), sql) {
        (Some(plan), _) => dbc.runtime.block_on(client.begin_execute_prepared(
            &mut plan.stmt,
            params,
            &mut orphaned,
            options,
        )),
        (None, Some(sql)) => dbc
            .runtime
            .block_on(client.begin_sp_executesql(sql, params, options)),
        (None, None) => {
            error!("SQLParamData: deferred sequence has neither a plan nor SQL text");
            vector_dimensions.restore_if_unsent(stmt, &client);
            return_client_idle(dbc, statement_handle, client);
            clear_exec_started(stmt);
            return Some(SQL_ERROR);
        }
    };

    // The plan goes back before either outcome is reported, exactly as the
    // immediate path does: a failure must still leave the statement prepared.
    match begin_result {
        Ok(StreamedParamStatus::NeedData { .. }) => {
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                // The RPC is open and the client is in hand, so it cannot be
                // parked back on a statement whose lock is unusable. Hand it to
                // the DBC rather than dropping it, or the connection is left
                // busy with no client for the rest of its life.
                error!("SQLParamData: stmt mutex poisoned parking the opened RPC");
                return_client_idle(dbc, statement_handle, client);
                return Some(SQL_ERROR);
            };
            let Some(dae) = stmt_state.dae.as_mut() else {
                error!("SQLParamData: DAE sequence vanished with its RPC open");
                stmt_state.prepared = prepared;
                stmt_state.pending_unprepare = orphaned;
                drop(stmt_state);
                return_client_idle(dbc, statement_handle, client);
                return Some(SQL_ERROR);
            };
            // Back onto the *sequence*, not the statement: the sequence outlives
            // this call and its closing `take_dae` restores `StmtState` from
            // these fields, so writing them to the statement here would have
            // that restore overwrite the live plan with `None` -- leaving a
            // successful mixed execute unprepared and skipping the no-row drain
            // its `was_prepared` check gates.
            dae.restore_plan(prepared, orphaned);
            dae.fractional_truncated = fractional_truncated;
            dae.begin_streaming_phase(client, collation);
            None
        }
        Ok(StreamedParamStatus::Complete(_)) => {
            // Unreachable: this runs only while a streamed parameter is still
            // open, so the RPC cannot have completed. Torn down all the same --
            // the sequence is a husk by now, its client checked out and its plan
            // and collected values taken, so leaving it installed would keep the
            // statement in "Need Data" over state nothing can complete.
            error!("SQLParamData: deferred RPC completed despite a streamed parameter");
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                let parked = stmt_state.take_dae();
                debug_assert!(parked.is_none(), "the client is checked out by this call");
                stmt_state.prepared = prepared;
                stmt_state.pending_unprepare = orphaned;
            }
            Some(finish_execute_with_param_warning(
                dbc,
                stmt,
                statement_handle,
                client,
                "SQLParamData",
                fractional_truncated,
            ))
        }
        Err(e) => {
            error!(%e, "SQLParamData: opening the deferred RPC failed");
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                // The sequence cannot be resumed: its client is checked out and
                // its plan, collected values and prebuilt parameters were all
                // taken to open the RPC. Leaving it installed would keep
                // `needs_data()` true after this call returns `SQL_ERROR`, so
                // the application could drive `SQLPutData` against a husk.
                let parked = stmt_state.take_dae();
                debug_assert!(parked.is_none(), "the client is checked out by this call");
                stmt_state.prepared = prepared;
                stmt_state.pending_unprepare = orphaned;
                stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
            }
            vector_dimensions.restore_if_unsent(stmt, &client);
            Some(fail_with_tds(dbc, stmt, statement_handle, client, &e))
        }
    }
}

/// Runs the execute a data-at-execution sequence deferred, now that every value
/// has been collected.
///
/// The whole parameter list is rebuilt from the application's bindings and the
/// collected buffers, so the values go out declared and bounded by the same
/// conversion a materialized execute uses; the request itself is then the
/// ordinary `sp_execute` / `sp_executesql` one, not a streamed variant
/// (AB#47590).
fn run_deferred_execute(
    dbc: &crate::handles::DbcHandle,
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
) -> SqlReturn {
    // Take everything the execute needs, and end the sequence, in one critical
    // section: a statement observed between the two would look idle but
    // unprepared.
    let cancel_handle = match stmt.execution_cancel() {
        Ok(handle) => handle,
        Err(rc) => return rc,
    };
    let taken = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLParamData: stmt mutex poisoned starting the deferred execute");
            return SQL_ERROR;
        };
        let Some(dae) = stmt_state.dae.as_mut() else {
            error!("SQLParamData: DAE sequence vanished before the deferred execute");
            return SQL_ERROR;
        };
        let collected = std::mem::take(&mut dae.buffered);
        let mut tvp_cells = std::mem::take(&mut dae.tvp_cells);
        let tvp_row_counts = std::mem::take(&mut dae.tvp_row_counts);
        let dae_params = dae.params().to_vec();
        let prebuilt = std::mem::take(&mut dae.prebuilt);
        let sql = dae.sql.take();
        let timeout_secs = dae.timeout_secs;
        let vector_dimensions = std::mem::take(&mut dae.vector_dimensions);
        let prepared = dae.take_prepared();
        let mut orphaned = dae.take_orphaned();

        let (params, fractional_truncated) = match rebuild_deferred_params(
            &mut stmt_state,
            prebuilt,
            &collected,
            &dae_params,
            &mut tvp_cells,
            &tvp_row_counts,
            &std::collections::BTreeSet::new(),
            "SQLParamData",
        ) {
            Ok(params) => params,
            Err(rc) => {
                // Nothing was sent, so the statement goes back to being merely
                // prepared rather than needing a cancel.
                let client = stmt_state.take_dae();
                stmt_state.prepared = prepared;
                stmt_state.pending_unprepare = orphaned.take();
                stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
                drop(stmt_state);
                if let Some(client) = client {
                    vector_dimensions.restore_if_unsent(stmt, &client);
                    return_client_idle(dbc, statement_handle, client);
                }
                return rc;
            }
        };

        let client = stmt_state.take_dae();
        // `EXEC_STARTED` deliberately stays set across the execute below, exactly
        // as the immediate path holds it for its whole round trip and lets
        // `finish_execute` / `fail_with_tds` clear it. Clearing it here would
        // open a window in which a concurrent `SQLPrepareW` passes its
        // active-execute guard and installs a plan that the `prepared` restore
        // after the execute would then silently overwrite.
        (
            client,
            params,
            prepared,
            orphaned,
            sql,
            timeout_secs,
            fractional_truncated,
            vector_dimensions,
        )
    };

    let (
        client,
        params,
        mut prepared,
        mut orphaned,
        sql,
        timeout_secs,
        fractional_truncated,
        vector_dimensions,
    ) = taken;
    let Some(mut client) = client else {
        error!("SQLParamData: deferred sequence has no client to execute on");
        clear_exec_started(stmt);
        return SQL_ERROR;
    };

    let options = ExecuteOptions::new()
        .timeout_secs(timeout_secs)
        .cancel(&cancel_handle);
    let pending = super::ird::clear_for_send(stmt, &client);
    let exec_result = match (prepared.as_mut(), sql) {
        (Some(plan), _) => dbc
            .runtime
            .block_on(client.execute_prepared(&mut plan.stmt, params, &mut orphaned, options))
            .map(|_| ()),
        (None, Some(sql)) => dbc
            .runtime
            .block_on(client.execute_sp_executesql(sql, params, options))
            .map(|_| ()),
        (None, None) => {
            error!("SQLParamData: deferred sequence has neither a plan nor SQL text");
            vector_dimensions.restore_if_unsent(stmt, &client);
            return_client_idle(dbc, statement_handle, client);
            clear_exec_started(stmt);
            return SQL_ERROR;
        }
    };

    // Give the plan back before reporting either outcome, exactly as the
    // immediate path does: a failure must still leave the statement prepared.
    if let Ok(mut stmt_state) = stmt.inner.lock() {
        stmt_state.prepared = prepared;
        stmt_state.pending_unprepare = orphaned;
    }

    if let Err(e) = exec_result {
        error!(%e, "SQLParamData: deferred execute failed");
        pending.restore_if_unsent(stmt, &client);
        vector_dimensions.restore_if_unsent(stmt, &client);
        return fail_with_tds(dbc, stmt, statement_handle, client, &e);
    }

    finish_execute_with_param_warning(
        dbc,
        stmt,
        statement_handle,
        client,
        "SQLParamData",
        fractional_truncated,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::{SQL_C_CHAR, SQL_NULL_HANDLE, SQL_VARCHAR, SqlLen};
    use crate::handles::stmt::{DaeParam, DaeState, DaeTarget};
    use crate::test_support::TestHandles;

    fn open_dae(expected_len: Option<usize>) -> DaeState {
        DaeState::for_test(
            vec![DaeParam::unbounded(0, std::ptr::null_mut(), expected_len)],
            Some(0),
        )
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        let mut p: SqlPointer = std::ptr::null_mut();
        let ret = unsafe { sql_param_data(SQL_NULL_HANDLE, &mut p) };
        assert_eq!(ret, SQL_INVALID_HANDLE);
    }

    #[test]
    fn without_need_data_state_returns_hy010() {
        let h = TestHandles::with_env_dbc_stmt();
        let mut p: SqlPointer = std::ptr::null_mut();
        let ret = unsafe { sql_param_data(h.stmt, &mut p) };
        assert_eq!(ret, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, ERR_FUNCTION_SEQUENCE.state);
    }

    #[test]
    fn first_call_returns_the_staged_dae_token() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut token = 0u8;
        let token_ptr = (&raw mut token).cast();
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(DaeState::for_test(
                vec![DaeParam::unbounded(0, token_ptr, None)],
                None,
            ));
        }

        let mut returned = std::ptr::null_mut();
        let ret = unsafe { sql_param_data(h.stmt, &mut returned) };
        assert_eq!(ret, SQL_NEED_DATA);
        assert_eq!(returned, token_ptr);
    }

    #[test]
    fn mixed_tvp_rows_enforce_each_cells_declared_dae_length() {
        use crate::api::exports::{SQLParamData, SQLPutData};
        use crate::api::odbc_types::{SQL_LEN_DATA_AT_EXEC_OFFSET, SQL_SUCCESS};
        use mssql_tds::test_client_support::tds_client_from_tokens;

        for supplied in [0usize, 2, 3, 4] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let dbc = stmt.parent_dbc();
            let client = {
                let mut state = dbc.inner.lock().unwrap();
                state.wire.install(tds_client_from_tokens(Vec::new()));
                state.wire.take_lease_for_test(h.stmt)
            };
            let mut indicators = [1, SQL_LEN_DATA_AT_EXEC_OFFSET - 3];
            let mut first_value = b'a';
            let row = |index| {
                let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), None);
                param.binding.column_size = 2;
                param.with_target(DaeTarget::TvpRowControl {
                    tvp_index: 0,
                    row_index: index,
                })
            };
            let mut bound = DaeParam::unbounded(0, (&raw mut first_value).cast(), None)
                .with_binding_types(SQL_C_CHAR, crate::api::odbc_types::SQL_VARCHAR)
                .with_target(DaeTarget::TvpCell {
                    tvp_index: 0,
                    row_index: 0,
                    column_index: 0,
                });
            bound.binding.column_size = 10;
            bound.binding.strlen_or_ind_ptr = &raw mut indicators[0];
            bound.binding.octet_length_ptr = &raw mut indicators[0];
            let mut deferred = bound.clone().with_target(DaeTarget::TvpCell {
                tvp_index: 0,
                row_index: 1,
                column_index: 0,
            });
            deferred.binding.strlen_or_ind_ptr = &raw mut indicators[1];
            deferred.binding.octet_length_ptr = &raw mut indicators[1];
            let mut params = vec![row(0), bound, row(1), deferred, row(2)];
            for param in &mut params {
                param.set_buffered(true);
            }
            stmt.inner.lock().unwrap().dae =
                Some(DaeState::new(client, None, None, params).deferred(Vec::new(), None, 0));
            let mut token = std::ptr::null_mut();
            assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
            assert_eq!(
                unsafe { SQLPutData(h.stmt, 1usize as SqlPointer, 2) },
                SQL_SUCCESS
            );
            assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
            assert_eq!(
                stmt.inner
                    .lock()
                    .unwrap()
                    .dae
                    .as_ref()
                    .unwrap()
                    .current_param()
                    .unwrap()
                    .expected_len,
                Some(3)
            );
            let bytes = [b'x'; 4];
            let rc = unsafe {
                SQLPutData(
                    h.stmt,
                    bytes.as_ptr().cast_mut().cast(),
                    SqlLen::try_from(supplied).unwrap(),
                )
            };
            if supplied > 3 {
                assert_eq!(rc, SQL_ERROR);
            } else {
                assert_eq!(rc, SQL_SUCCESS);
                assert_eq!(
                    unsafe { SQLParamData(h.stmt, &mut token) },
                    if supplied == 3 {
                        SQL_NEED_DATA
                    } else {
                        SQL_ERROR
                    }
                );
            }
            if supplied != 3 {
                assert_eq!(
                    stmt.inner.lock().unwrap().diag_records[0].sql_state,
                    ERR_DAE_LENGTH_MISMATCH.state
                );
            }
        }
    }

    fn tvp_array_dae(
        h: &TestHandles,
        values: &mut [i32; 2],
        indicators: &mut [SqlLen; 2],
        lengths: &mut [SqlLen; 2],
    ) -> DaeState {
        tvp_array_dae_with_capacity(h, values, indicators, lengths, 2)
    }

    fn tvp_array_dae_with_capacity(
        h: &TestHandles,
        values: &mut [i32; 2],
        indicators: &mut [SqlLen; 2],
        lengths: &mut [SqlLen; 2],
        capacity: crate::api::odbc_types::SqlULen,
    ) -> DaeState {
        let tvp = crate::params::BoundParam {
            input_output_type: crate::api::odbc_types::SQL_PARAM_INPUT,
            c_type: crate::api::odbc_types::SQL_C_BINARY,
            sql_type: crate::api::odbc_types::SQL_SS_TABLE,
            column_size: capacity,
            decimal_digits: 0,
            app_datetime_interval_code: None,
            sql_datetime_interval_code: None,
            app_precision: 0,
            app_scale: 0,
            parameter_value_ptr: std::ptr::null_mut(),
            buffer_length: 0,
            strlen_or_ind_ptr: std::ptr::null_mut(),
            octet_length_ptr: std::ptr::null_mut(),
        };
        let column = crate::params::BoundParam {
            c_type: crate::api::odbc_types::SQL_C_SLONG,
            sql_type: crate::api::odbc_types::SQL_INTEGER,
            column_size: 10,
            buffer_length: std::mem::size_of::<i32>() as SqlLen,
            parameter_value_ptr: values.as_mut_ptr().cast(),
            strlen_or_ind_ptr: indicators.as_mut_ptr(),
            octet_length_ptr: indicators.as_mut_ptr(),
            ..tvp
        };
        let mut params = crate::api::exec_common::build_tvp_dae_params(
            0,
            &tvp,
            None,
            &[Some(column)],
            0,
            crate::api::odbc_types::SQL_BIND_BY_COLUMN,
            false,
            None,
            false,
        )
        .unwrap();
        for param in &mut params {
            if let Some(cell_binding) = param.tvp_cell_binding.as_mut() {
                cell_binding.binding.strlen_or_ind_ptr = indicators.as_mut_ptr();
                cell_binding.binding.octet_length_ptr = lengths.as_mut_ptr();
            }
        }
        params.push(DaeParam::unbounded(1, std::ptr::null_mut(), None));
        DaeState::new(
            crate::handles::wire::WireLease::detached_for_test(
                mssql_tds::test_client_support::tds_client_from_tokens(Vec::new()),
                h.stmt,
            ),
            None,
            None,
            params,
        )
        .deferred(Vec::new(), Some("SELECT ?".into()), 0)
    }

    #[test]
    fn tvp_dae_accepts_a_two_row_batch() {
        use crate::api::exports::{SQLParamData, SQLPutData};
        use crate::api::odbc_types::SQL_SUCCESS;
        use mssql_tds::datatypes::sqltypes::SqlType;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut values = [11, 999];
        let mut indicators = [std::mem::size_of::<i32>() as SqlLen; 2];
        let mut lengths = indicators;
        stmt.inner.lock().unwrap().dae = Some(tvp_array_dae(
            &h,
            &mut values,
            &mut indicators,
            &mut lengths,
        ));

        let mut token = std::ptr::null_mut();
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        assert_eq!(
            unsafe { SQLPutData(h.stmt, 1usize as SqlPointer, 2) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().unwrap();
        assert_eq!(dae.tvp_row_counts.get(&0), Some(&2));
        assert_eq!(dae.tvp_cells[0].value, Some(SqlType::Int(Some(11))));
        assert_eq!(dae.tvp_cells[1].value, Some(SqlType::Int(Some(999))));
        assert_eq!(dae.tvp_cells[0].row_index, 0);
        assert_eq!(dae.tvp_cells[1].row_index, 1);
    }

    #[test]
    fn tvp_dae_refilled_single_row_batches_restart_at_array_row_zero() {
        use crate::api::exports::{SQLParamData, SQLPutData};
        use crate::api::odbc_types::SQL_SUCCESS;
        use mssql_tds::datatypes::sqltypes::SqlType;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut values = [11, 999];
        let mut indicators = [std::mem::size_of::<i32>() as SqlLen; 2];
        let mut lengths = indicators;
        stmt.inner.lock().unwrap().dae = Some(tvp_array_dae(
            &h,
            &mut values,
            &mut indicators,
            &mut lengths,
        ));

        let mut token = std::ptr::null_mut();
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        assert_eq!(
            unsafe { SQLPutData(h.stmt, 1usize as SqlPointer, 1) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        values[0] = 22;
        assert_eq!(values[0], 22);
        assert_eq!(
            unsafe { SQLPutData(h.stmt, 1usize as SqlPointer, 1) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().unwrap();
        assert_eq!(dae.tvp_row_counts.get(&0), Some(&2));
        assert_eq!(dae.tvp_cells[0].value, Some(SqlType::Int(Some(11))));
        assert_eq!(dae.tvp_cells[1].value, Some(SqlType::Int(Some(22))));
        assert_eq!(dae.tvp_cells[0].row_index, 0);
        assert_eq!(dae.tvp_cells[1].row_index, 1);
    }

    #[test]
    fn tvp_dae_batches_cannot_exceed_the_bound_capacity() {
        use crate::api::exports::{SQLParamData, SQLPutData};
        use crate::api::odbc_types::SQL_SUCCESS;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut values = [11, 999];
        let mut indicators = [std::mem::size_of::<i32>() as SqlLen; 2];
        let mut lengths = indicators;
        stmt.inner.lock().unwrap().dae = Some(tvp_array_dae(
            &h,
            &mut values,
            &mut indicators,
            &mut lengths,
        ));

        let mut token = std::ptr::null_mut();
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        assert_eq!(
            unsafe { SQLPutData(h.stmt, 1usize as SqlPointer, 2) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);

        assert_eq!(
            unsafe { SQLPutData(h.stmt, 1usize as SqlPointer, 2) },
            SQL_ERROR
        );

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_INVALID_STRING_OR_BUFFER_LENGTH.state
        );
        let dae = state.dae.as_ref().unwrap();
        assert_eq!(dae.tvp_row_counts.get(&0), Some(&2));
        assert_eq!(dae.tvp_cells.len(), 2);
    }

    #[test]
    fn tvp_dae_batches_accumulate_up_to_focused_capacity() {
        use crate::api::exports::{SQLParamData, SQLPutData};
        use crate::api::odbc_types::SQL_SUCCESS;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut values = [11, 999];
        let mut indicators = [std::mem::size_of::<i32>() as SqlLen; 2];
        let mut lengths = indicators;
        stmt.inner.lock().unwrap().dae = Some(tvp_array_dae_with_capacity(
            &h,
            &mut values,
            &mut indicators,
            &mut lengths,
            6,
        ));

        let mut token = std::ptr::null_mut();
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        for _ in 0..3 {
            assert_eq!(
                unsafe { SQLPutData(h.stmt, 1usize as SqlPointer, 2) },
                SQL_SUCCESS
            );
            assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        }
        assert_eq!(
            unsafe { SQLPutData(h.stmt, 1usize as SqlPointer, 2) },
            SQL_ERROR
        );

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_INVALID_STRING_OR_BUFFER_LENGTH.state
        );
        let dae = state.dae.as_ref().unwrap();
        assert_eq!(dae.tvp_row_counts.get(&0), Some(&6));
    }

    #[test]
    fn tvp_null_indicator_overrides_separate_dae_length_marker() {
        use crate::api::exports::{SQLParamData, SQLPutData};
        use crate::api::odbc_types::{SQL_DATA_AT_EXEC, SQL_NEED_DATA, SQL_SUCCESS};
        use mssql_tds::datatypes::sqltypes::SqlType;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut values = [11, 999];
        let mut indicators = [crate::api::odbc_types::SQL_NULL_DATA, 0];
        let mut lengths = [SQL_DATA_AT_EXEC, 0];
        stmt.inner.lock().unwrap().dae = Some(tvp_array_dae(
            &h,
            &mut values,
            &mut indicators,
            &mut lengths,
        ));

        let mut token = std::ptr::null_mut();
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        assert_eq!(
            unsafe { SQLPutData(h.stmt, 1usize as SqlPointer, 1) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().unwrap();
        assert_eq!(
            dae.tvp_cells[0].value,
            Some(SqlType::Int(None)),
            "the independent NULL indicator must win over SQL_DATA_AT_EXEC"
        );
        assert!(matches!(
            dae.current_param().map(|param| param.target),
            Some(DaeTarget::TvpRowControl { row_index: 1, .. })
        ));
    }

    #[test]
    fn fixed_tvp_parent_collects_bound_cells_before_offering_only_dae_tokens() {
        use crate::api::exports::{SQLParamData, SQLPutData};
        use crate::api::odbc_types::{
            SQL_BIND_BY_COLUMN, SQL_DATA_AT_EXEC, SQL_NULL_DATA, SQL_SUCCESS,
        };
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut values = *b"123";
        let mut indicators = [1, SQL_DATA_AT_EXEC, SQL_NULL_DATA];
        let tvp = crate::params::BoundParam {
            input_output_type: crate::api::odbc_types::SQL_PARAM_INPUT,
            c_type: crate::api::odbc_types::SQL_C_BINARY,
            sql_type: crate::api::odbc_types::SQL_SS_TABLE,
            column_size: 3,
            decimal_digits: 0,
            app_datetime_interval_code: None,
            sql_datetime_interval_code: None,
            app_precision: 0,
            app_scale: 0,
            parameter_value_ptr: std::ptr::null_mut(),
            buffer_length: 0,
            strlen_or_ind_ptr: std::ptr::null_mut(),
            octet_length_ptr: std::ptr::null_mut(),
        };
        let column = crate::params::BoundParam {
            c_type: crate::api::odbc_types::SQL_C_CHAR,
            sql_type: crate::api::odbc_types::SQL_INTEGER,
            column_size: 10,
            parameter_value_ptr: values.as_mut_ptr().cast(),
            buffer_length: 1,
            strlen_or_ind_ptr: indicators.as_mut_ptr(),
            octet_length_ptr: indicators.as_mut_ptr(),
            ..tvp
        };
        let mut other_values = *b"456";
        let mut other_lengths = [1; 3];
        let other_column = crate::params::BoundParam {
            parameter_value_ptr: other_values.as_mut_ptr().cast(),
            strlen_or_ind_ptr: other_lengths.as_mut_ptr(),
            octet_length_ptr: other_lengths.as_mut_ptr(),
            ..column
        };
        let mut params = crate::api::exec_common::build_tvp_dae_params(
            0,
            &tvp,
            None,
            &[Some(column), Some(other_column)],
            0,
            SQL_BIND_BY_COLUMN,
            false,
            Some(3),
            false,
        )
        .unwrap();
        let mut trailing = DaeParam::unbounded(1, 0x1234usize as SqlPointer, None);
        trailing.set_buffered(true);
        params.push(trailing);
        let dae = DaeState::new(
            crate::handles::wire::WireLease::detached_for_test(
                mssql_tds::test_client_support::tds_client_from_tokens(Vec::new()),
                h.stmt,
            ),
            None,
            None,
            params,
        )
        .with_tvp_row_counts(std::collections::BTreeMap::from([(0, 3)]))
        .deferred(Vec::new(), Some("SELECT ?".into()), 0);
        stmt.inner.lock().unwrap().dae = Some(dae);
        let mut token = std::ptr::null_mut();
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        assert_eq!(token, unsafe { values.as_mut_ptr().add(1) }.cast());
        {
            let state = stmt.inner.lock().unwrap();
            let dae = state.dae.as_ref().unwrap();
            assert_eq!(
                dae.tvp_row_counts,
                std::collections::BTreeMap::from([(0, 3)])
            );
            assert_eq!(dae.tvp_cells.len(), 2);
            assert!(dae.tvp_cells.capacity() >= 6);
            assert_eq!(
                dae.tvp_cells[0].value,
                Some(mssql_tds::datatypes::sqltypes::SqlType::Int(Some(1)))
            );
        }
        assert_eq!(
            unsafe { SQLPutData(h.stmt, (&raw mut values[1]).cast(), 1) },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { SQLParamData(h.stmt, &mut token) },
            SQL_NEED_DATA,
            "{:?}",
            stmt.inner.lock().unwrap().diag_records
        );
        assert_eq!(token, 0x1234usize as SqlPointer);
        assert_eq!(
            stmt.inner
                .lock()
                .unwrap()
                .dae
                .as_ref()
                .unwrap()
                .tvp_cells
                .len(),
            6
        );
    }

    #[test]
    fn tvp_dae_sequence_collects_mixed_cells_and_stops_at_false_row_marker() {
        use crate::api::exports::{SQLParamData as sql_param_data, SQLPutData as sql_put_data};
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut bound_value = 42i32;
        let mut null_indicator = crate::api::odbc_types::SQL_NULL_DATA;
        let mut cell_indicator = crate::api::odbc_types::SQL_DATA_AT_EXEC;
        let mut bound_cell = DaeParam::unbounded(0, (&raw mut bound_value).cast(), None)
            .with_binding_types(
                crate::api::odbc_types::SQL_C_SLONG,
                crate::api::odbc_types::SQL_INTEGER,
            )
            .with_target(DaeTarget::TvpCell {
                tvp_index: 0,
                row_index: 0,
                column_index: 0,
            });
        bound_cell.set_buffered(true);
        let mut null_cell = bound_cell.clone().with_target(DaeTarget::TvpCell {
            tvp_index: 0,
            row_index: 0,
            column_index: 1,
        });
        null_cell.binding.parameter_value_ptr = std::ptr::null_mut();
        null_cell.binding.strlen_or_ind_ptr = &mut null_indicator;
        null_cell.binding.octet_length_ptr = &mut null_indicator;
        let mut row0 = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 0,
            },
        );
        row0.binding.column_size = 2;
        row0.set_buffered(true);
        let mut cell0 =
            DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(DaeTarget::TvpCell {
                tvp_index: 0,
                row_index: 0,
                column_index: 2,
            });
        cell0.set_buffered(true);
        cell0.binding.strlen_or_ind_ptr = &mut cell_indicator;
        cell0.binding.octet_length_ptr = &mut cell_indicator;
        let mut row1 = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 1,
            },
        );
        row1.binding.column_size = 2;
        row1.set_buffered(true);
        let mut cell1 =
            DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(DaeTarget::TvpCell {
                tvp_index: 0,
                row_index: 1,
                column_index: 0,
            });
        cell1.set_buffered(true);
        let mut end = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 2,
            },
        );
        end.binding.column_size = 2;
        end.set_buffered(true);
        let mut next_parameter = DaeParam::unbounded(1, std::ptr::null_mut(), None);
        next_parameter.set_buffered(true);
        let dae = DaeState::new(
            crate::handles::wire::WireLease::detached_for_test(
                tds_client_from_tokens(Vec::new()),
                h.stmt,
            ),
            None,
            None,
            vec![
                row0,
                bound_cell,
                null_cell,
                cell0,
                row1,
                cell1,
                end,
                next_parameter,
            ],
        )
        .deferred(Vec::new(), Some("SELECT ?".into()), 0);
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(dae);
        }

        let mut token = std::ptr::null_mut();
        assert_eq!(unsafe { sql_param_data(h.stmt, &mut token) }, SQL_NEED_DATA);
        assert_eq!(
            unsafe { sql_put_data(h.stmt, 1usize as SqlPointer, 1) },
            crate::api::odbc_types::SQL_SUCCESS
        );

        assert_eq!(unsafe { sql_param_data(h.stmt, &mut token) }, SQL_NEED_DATA);
        let cell_bytes = [42u8];
        assert_eq!(
            unsafe {
                sql_put_data(
                    h.stmt,
                    cell_bytes.as_ptr().cast_mut().cast(),
                    SqlLen::try_from(cell_bytes.len()).unwrap(),
                )
            },
            crate::api::odbc_types::SQL_SUCCESS
        );

        assert_eq!(unsafe { sql_param_data(h.stmt, &mut token) }, SQL_NEED_DATA);
        assert_eq!(
            unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), 0) },
            crate::api::odbc_types::SQL_SUCCESS
        );
        assert_eq!(unsafe { sql_param_data(h.stmt, &mut token) }, SQL_NEED_DATA);

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().unwrap();
        assert!(matches!(
            dae.current_param().unwrap().target,
            DaeTarget::Parameter
        ));
        assert_eq!(dae.tvp_row_counts.get(&0), Some(&1));
        assert_eq!(dae.tvp_cells.len(), 3);
        assert_eq!(
            dae.tvp_cells[0].value,
            Some(mssql_tds::datatypes::sqltypes::SqlType::Int(Some(42)))
        );
        assert_eq!(
            dae.tvp_cells[1].value,
            Some(mssql_tds::datatypes::sqltypes::SqlType::Int(None))
        );
        assert_eq!(dae.tvp_cells[2].bytes, cell_bytes);
        assert_eq!(dae.tvp_cells[0].row_index, 0);
    }

    #[test]
    fn second_call_without_put_data_returns_hy010() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(open_dae(None));
        }

        let mut p: SqlPointer = std::ptr::null_mut();
        let ret = unsafe { sql_param_data(h.stmt, &mut p) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, ERR_FUNCTION_SEQUENCE.state);
        assert!(!state.needs_data());
    }

    /// A concurrent call on the same statement can hold the client when this
    /// one tries to close a transcoded parameter (`checkout_client` returns
    /// `None`, the same condition `DaeState::for_test`'s parked-client-free
    /// setup exercises here). The client is checked out *before* the carry is
    /// drained, so this failure must not lose the partial character a retry
    /// would need: it has to see the same bytes it would have seen if this
    /// call had never happened.
    #[test]
    fn failed_checkout_leaves_the_carry_and_the_sequence_intact() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), None);
            param.transcode = Some(crate::conversion::param_convert::DaeTranscode::new(
                SQL_C_CHAR,
                crate::api::odbc_types::SQL_WVARCHAR,
                mssql_tds::token::tokens::SqlCollation::default(),
            ));
            let mut dae = DaeState::for_test(vec![param], Some(0));
            dae.progress.put_data_called = true;
            // A lead byte whose continuation has not arrived yet.
            dae.progress.carry = vec![0xC3];
            state.dae = Some(dae);
        }

        let mut p: SqlPointer = std::ptr::null_mut();
        let ret = unsafe { sql_param_data(h.stmt, &mut p) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, ERR_FUNCTION_SEQUENCE.state);
        assert!(state.needs_data(), "sequence must stay open for a retry");
        assert_eq!(
            state.dae.as_ref().unwrap().progress.carry,
            vec![0xC3],
            "the pending partial character must survive a failed checkout"
        );
    }

    #[test]
    fn buffered_boundary_preserves_input_when_the_client_is_checked_out() {
        use crate::api::exports::SQLParamData;
        use crate::api::odbc_types::SQL_INTEGER;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut param = DaeParam::unbounded(1, std::ptr::null_mut(), None)
            .with_binding_types(SQL_C_CHAR, SQL_INTEGER);
        param.set_buffered(true);
        let mut dae = DaeState::for_test(vec![param], Some(0)).with_streaming_buffered();
        dae.progress.put_data_called = true;
        dae.progress.buffer = b"123".to_vec();
        stmt.inner.lock().unwrap().dae = Some(dae);

        assert_eq!(
            unsafe { SQLParamData(h.stmt, std::ptr::null_mut()) },
            SQL_ERROR
        );
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, ERR_FUNCTION_SEQUENCE.state);
        assert_eq!(state.dae.as_ref().unwrap().progress.buffer, b"123");
    }

    #[test]
    fn interleaved_buffered_char_tail_reports_truncation_and_releases_the_connection() {
        use crate::api::exports::{SQLBindParameter, SQLExecDirectW, SQLParamData, SQLPutData};
        use crate::api::odbc_types::{
            SQL_C_BINARY, SQL_CHAR, SQL_DATA_AT_EXEC, SQL_NTS, SQL_PARAM_INPUT, SQL_SUCCESS,
            SQL_VARBINARY,
        };
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens_capturing};
        use mssql_tds::token::tokens::SqlCollation;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let (mut client, sent) =
            tds_client_from_tokens_capturing(vec![done_no_more(), done_no_more()]);
        client.set_database_collation_for_test(SqlCollation {
            info: 0x0409,
            col_flags: 0x40,
            ..SqlCollation::default()
        });
        stmt.parent_dbc()
            .inner
            .lock()
            .unwrap()
            .wire
            .put_client_for_test(client);

        let mut tokens = [0u8; 2];
        let mut indicators = [SQL_DATA_AT_EXEC; 2];
        for (i, (c_type, sql_type, size)) in
            [(SQL_C_BINARY, SQL_VARBINARY, 0), (SQL_C_CHAR, SQL_CHAR, 1)]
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
        let execute = |text: &str| {
            let sql: Vec<u16> = text.encode_utf16().chain([0]).collect();
            unsafe { SQLExecDirectW(h.stmt, sql.as_ptr(), SQL_NTS.into()) }
        };
        let mut token = std::ptr::null_mut();
        assert_eq!(execute("SELECT ?, ?"), SQL_NEED_DATA);
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        let mut lob = vec![0xABu8; 16 * 1024];
        assert_eq!(
            unsafe { SQLPutData(h.stmt, lob.as_mut_ptr().cast(), lob.len() as SqlLen) },
            SQL_SUCCESS
        );
        assert!(
            sent.lock()
                .unwrap()
                .windows(64)
                .any(|bytes| bytes == [0xAB; 64])
        );
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        let mut partial = [0xC3u8];
        assert_eq!(
            unsafe { SQLPutData(h.stmt, partial.as_mut_ptr().cast(), 1) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_ERROR);
        {
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records.len(), 1);
            crate::test_support::assert_last_diag(&state.diag_records, ERR_PARAM_STRING_TRUNCATION);
        }
        assert_eq!(execute("SET NOCOUNT ON"), SQL_SUCCESS);
    }

    #[test]
    fn buffered_partial_utf8_overflow_is_reported_at_close() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let limit =
                crate::conversion::param_convert::dae_length_limit(SQL_C_CHAR, SQL_VARCHAR, 1)
                    .unwrap()
                    .unwrap();
            let collation = mssql_tds::token::tokens::SqlCollation {
                info: 0x0409,
                lcid_language_id: 0,
                col_flags: 0x40,
                sort_id: 0,
            };
            let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), None)
                .with_binding_types(SQL_C_CHAR, SQL_VARCHAR)
                .with_length_limit(limit);
            param.transcode = Some(crate::conversion::param_convert::DaeTranscode::new(
                SQL_C_CHAR,
                SQL_VARCHAR,
                collation,
            ));
            let mut dae = DaeState::for_test(vec![param], Some(0));
            dae.deferred = true;
            dae.progress.put_data_called = true;
            dae.progress.bytes_sent = 1;
            dae.progress.buffer = vec![0xC3];
            dae.progress.carry = vec![0xC3];
            state.dae = Some(dae);
        }

        let mut p: SqlPointer = std::ptr::null_mut();
        assert_eq!(unsafe { sql_param_data(h.stmt, &mut p) }, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_PARAM_STRING_TRUNCATION.state
        );
    }

    #[test]
    fn short_declared_dae_length_returns_22026() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut dae = open_dae(Some(3));
            dae.progress.put_data_called = true;
            dae.progress.bytes_sent = 2;
            state.dae = Some(dae);
        }

        let mut p: SqlPointer = std::ptr::null_mut();
        let ret = unsafe { sql_param_data(h.stmt, &mut p) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_DAE_LENGTH_MISMATCH.state
        );
        assert!(!state.needs_data());
    }

    #[test]
    fn json_incomplete_character_at_param_data_aborts_and_clears_carry() {
        use crate::api::odbc_types::SQL_SS_JSON;
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let param = DaeParam::unbounded(0, std::ptr::null_mut(), None)
                .with_binding_types(crate::api::odbc_types::SQL_C_WCHAR, SQL_SS_JSON);
            let mut dae = DaeState::for_test(vec![param], Some(0));
            dae.progress.put_data_called = true;
            dae.progress.carry = vec![0x3d, 0xd8];
            state.dae = Some(dae);
        }
        let mut token = std::ptr::null_mut();
        assert_eq!(unsafe { sql_param_data(h.stmt, &mut token) }, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_DAE_LENGTH_MISMATCH.state
        );
        assert!(!state.needs_data());
    }

    #[test]
    fn json_deferred_wide_tail_is_validated_before_the_next_buffered_parameter() {
        use crate::api::exports::{SQLParamData, SQLPutData};
        use crate::api::odbc_types::{SQL_C_WCHAR, SQL_INTEGER, SQL_SS_JSON, SQL_SUCCESS};

        for (bytes, incomplete) in [
            (vec![0x5b], true),
            (vec![0x5b, 0, 0x3d, 0xd8], true),
            (vec![0x5b, 0, 0x3d, 0xd8, 0], true),
            (vec![0x5b, 0, 0x3d, 0xd8, 0, 0xde], false),
            (vec![0x5b, 0, 0x5d, 0], false),
            (vec![], false),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut json = DaeParam::unbounded(0, 1usize as SqlPointer, None)
                .with_binding_types(SQL_C_WCHAR, SQL_SS_JSON);
            json.transcode = Some(crate::conversion::param_convert::DaeTranscode::new(
                SQL_C_WCHAR,
                SQL_SS_JSON,
                mssql_tds::token::tokens::SqlCollation::default(),
            ));
            let mut trailing = DaeParam::unbounded(1, 2usize as SqlPointer, None)
                .with_binding_types(SQL_C_CHAR, SQL_INTEGER);
            trailing.set_buffered(true);
            let dae = DaeState::new(
                crate::handles::wire::WireLease::detached_for_test(
                    mssql_tds::test_client_support::tds_client_from_tokens(Vec::new()),
                    h.stmt,
                ),
                None,
                None,
                vec![json, trailing],
            )
            .deferred(Vec::new(), Some("SELECT ?, ?".into()), 0);
            stmt.inner.lock().unwrap().dae = Some(dae);
            let mut token = std::ptr::null_mut();
            assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
            let mut bytes = bytes;
            if bytes.is_empty() {
                assert_eq!(
                    unsafe { SQLPutData(h.stmt, bytes.as_mut_ptr().cast(), 0) },
                    SQL_SUCCESS
                );
            }
            for byte in &mut bytes {
                assert_eq!(
                    unsafe { SQLPutData(h.stmt, (byte as *mut u8).cast(), 1) },
                    SQL_SUCCESS
                );
            }
            let result = unsafe { SQLParamData(h.stmt, &mut token) };
            let state = stmt.inner.lock().unwrap();
            if incomplete {
                assert_eq!(result, SQL_ERROR, "{bytes:?}");
                assert_eq!(
                    state.diag_records[0].sql_state, ERR_DAE_LENGTH_MISMATCH.state,
                    "{bytes:?}"
                );
                assert!(!state.needs_data());
            } else {
                assert_eq!(result, SQL_NEED_DATA, "{bytes:?}");
                assert_eq!(token, 2usize as SqlPointer);
                assert_eq!(state.dae.as_ref().unwrap().buffered[0].1, bytes);
            }
        }
    }

    #[test]
    fn json_tvp_text_uses_nvarchar_rules_before_advancing_to_the_next_cell() {
        use crate::api::exports::{SQLParamData, SQLPutData};
        use crate::api::odbc_types::{
            SQL_C_WCHAR, SQL_DATA_AT_EXEC, SQL_INTEGER, SQL_SS_JSON, SQL_SUCCESS,
        };

        for (c_type, code_page, mut pieces, expected) in [
            (
                SQL_C_WCHAR,
                65001,
                vec![vec![0x3d_u8, 0xd8]],
                vec![0x3d, 0xd8],
            ),
            (
                SQL_C_WCHAR,
                65001,
                vec![vec![0x5b, 0, 0x3d, 0xd8]],
                vec![0x5b, 0, 0x3d, 0xd8],
            ),
            (SQL_C_WCHAR, 65001, vec![vec![0x5b]], vec![]),
            (
                SQL_C_WCHAR,
                65001,
                vec![vec![0x3d, 0xd8, 0]],
                vec![0x3d, 0xd8],
            ),
            (
                SQL_C_WCHAR,
                65001,
                vec![vec![0x3d, 0xd8], vec![0, 0xde]],
                vec![0x3d, 0xd8, 0, 0xde],
            ),
            (SQL_C_WCHAR, 65001, vec![vec![0x5b], vec![0]], vec![]),
            (
                SQL_C_WCHAR,
                65001,
                vec![vec![0x5b, 0, 0xff], vec![0x5d, 0, 0xaa]],
                vec![0x5b, 0, 0x5d, 0],
            ),
            (SQL_C_WCHAR, 65001, vec![vec![]], vec![]),
            (SQL_C_CHAR, 65001, vec![vec![0xe2]], vec![0xe2]),
            (SQL_C_CHAR, 932, vec![vec![0x82]], vec![0x82]),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut indicator = SQL_DATA_AT_EXEC;
            let mut json = DaeParam::unbounded(0, 1usize as SqlPointer, None)
                .with_binding_types(c_type, SQL_SS_JSON)
                .with_target(DaeTarget::TvpCell {
                    tvp_index: 0,
                    row_index: 0,
                    column_index: 0,
                });
            json.binding.strlen_or_ind_ptr = &raw mut indicator;
            json.binding.octet_length_ptr = &raw mut indicator;
            json.client_encoding =
                crate::conversion::client_encoding::ClientEncoding::for_code_page(code_page)
                    .unwrap();
            json.set_buffered(true);
            let mut trailing = DaeParam::unbounded(1, 2usize as SqlPointer, None)
                .with_binding_types(SQL_C_CHAR, SQL_INTEGER);
            trailing.set_buffered(true);
            stmt.inner.lock().unwrap().dae = Some(
                DaeState::new(
                    crate::handles::wire::WireLease::detached_for_test(
                        mssql_tds::test_client_support::tds_client_from_tokens(Vec::new()),
                        h.stmt,
                    ),
                    None,
                    None,
                    vec![json, trailing],
                )
                .with_tvp_row_counts(std::collections::BTreeMap::from([(0, 1)]))
                .deferred(Vec::new(), Some("SELECT ?, ?".into()), 0),
            );
            let mut token = std::ptr::null_mut();
            assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
            assert_eq!(token, 1usize as SqlPointer);
            for bytes in &mut pieces {
                assert_eq!(
                    unsafe {
                        SQLPutData(
                            h.stmt,
                            bytes.as_mut_ptr().cast(),
                            SqlLen::try_from(bytes.len()).unwrap(),
                        )
                    },
                    SQL_SUCCESS
                );
            }
            let result = unsafe { SQLParamData(h.stmt, &mut token) };
            let state = stmt.inner.lock().unwrap();
            assert_eq!(result, SQL_NEED_DATA, "{pieces:?}");
            assert_eq!(token, 2usize as SqlPointer);
            assert_eq!(state.dae.as_ref().unwrap().tvp_cells[0].bytes, expected);
        }
    }

    #[test]
    fn json_tvp_wchar_declared_length_counts_odd_application_bytes() {
        use crate::api::exports::{SQLParamData, SQLPutData};
        use crate::api::odbc_types::{
            SQL_C_WCHAR, SQL_INTEGER, SQL_LEN_DATA_AT_EXEC_OFFSET, SQL_SS_JSON, SQL_SUCCESS,
        };

        for (declared, second_put, close) in [
            (6, SQL_SUCCESS, SQL_NEED_DATA),
            (7, SQL_SUCCESS, SQL_ERROR),
            (5, SQL_ERROR, SQL_ERROR),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut indicator = SQL_LEN_DATA_AT_EXEC_OFFSET - declared;
            let mut json = DaeParam::unbounded(0, 1usize as SqlPointer, None)
                .with_binding_types(SQL_C_WCHAR, SQL_SS_JSON)
                .with_target(DaeTarget::TvpCell {
                    tvp_index: 0,
                    row_index: 0,
                    column_index: 0,
                });
            json.binding.strlen_or_ind_ptr = &raw mut indicator;
            json.binding.octet_length_ptr = &raw mut indicator;
            json.set_buffered(true);
            let mut trailing = DaeParam::unbounded(1, 2usize as SqlPointer, None)
                .with_binding_types(SQL_C_CHAR, SQL_INTEGER);
            trailing.set_buffered(true);
            stmt.inner.lock().unwrap().dae = Some(
                DaeState::new(
                    crate::handles::wire::WireLease::detached_for_test(
                        mssql_tds::test_client_support::tds_client_from_tokens(Vec::new()),
                        h.stmt,
                    ),
                    None,
                    None,
                    vec![json, trailing],
                )
                .with_tvp_row_counts(std::collections::BTreeMap::from([(0, 1)]))
                .deferred(Vec::new(), Some("SELECT ?, ?".into()), 0),
            );
            let mut token = std::ptr::null_mut();
            assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
            assert_eq!(token, 1usize as SqlPointer);
            let mut first = [0x5b_u8, 0, 0xff];
            let mut second = [0x5d_u8, 0, 0xaa];
            assert_eq!(
                unsafe { SQLPutData(h.stmt, first.as_mut_ptr().cast(), 3) },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe { SQLPutData(h.stmt, second.as_mut_ptr().cast(), 3) },
                second_put,
                "declared {declared}"
            );
            if second_put == SQL_SUCCESS {
                assert_eq!(
                    unsafe { SQLParamData(h.stmt, &mut token) },
                    close,
                    "declared {declared}"
                );
            }
            let state = stmt.inner.lock().unwrap();
            if close == SQL_NEED_DATA {
                assert_eq!(token, 2usize as SqlPointer);
                assert_eq!(
                    state.dae.as_ref().unwrap().tvp_cells[0].bytes,
                    [0x5b, 0, 0x5d, 0]
                );
            } else {
                assert_eq!(
                    state.diag_records[0].sql_state,
                    ERR_DAE_LENGTH_MISMATCH.state
                );
                assert!(state.dae.is_none());
            }
        }
    }

    #[test]
    fn json_buffered_cp932_partial_character_is_rejected_before_substitution() {
        use crate::api::odbc_types::{SQL_SS_JSON, SQL_SUCCESS};
        use crate::api::put_data::sql_put_data;
        use crate::conversion::client_encoding::ClientEncoding;

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), None)
                .with_binding_types(SQL_C_CHAR, SQL_SS_JSON);
            param.client_encoding = ClientEncoding::for_code_page(932).unwrap();
            param.set_buffered(true);
            state.dae = Some(DaeState::for_test(vec![param], Some(0)));
        }
        let mut bytes = [b'[', b'"', 0x82];
        assert_eq!(
            unsafe { sql_put_data(h.stmt, bytes.as_mut_ptr().cast(), 3) },
            SQL_SUCCESS
        );
        let mut token = std::ptr::null_mut();
        assert_eq!(unsafe { sql_param_data(h.stmt, &mut token) }, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_DAE_LENGTH_MISMATCH.state
        );
        assert!(!state.needs_data());
    }

    /// The payload of the last streamed PLP value in `sent`, the parameter's
    /// (`sp_executesql` streams its statement text first), after asserting each
    /// chunk is a whole number of UTF-16 code units.
    fn streamed_wide_payload(sent: &[u8]) -> Vec<u8> {
        const UNKNOWN_PLP_LENGTH: [u8; 8] = [0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        let start = sent
            .windows(UNKNOWN_PLP_LENGTH.len())
            .rposition(|window| window == UNKNOWN_PLP_LENGTH)
            .expect("a streamed PLP value")
            + UNKNOWN_PLP_LENGTH.len();
        let mut rest = &sent[start..];
        let mut payload = Vec::new();
        loop {
            let (length, tail) = rest.split_at(4);
            let length = u32::from_le_bytes(length.try_into().unwrap()) as usize;
            if length == 0 {
                return payload;
            }
            assert_eq!(
                length % 2,
                0,
                "PLP chunk of {length} bytes splits a code unit"
            );
            payload.extend_from_slice(&tail[..length]);
            rest = &tail[length..];
        }
    }

    /// AB#52277: msodbcsql sends only the whole code units of a `SQL_C_WCHAR`
    /// value, judged by its total length. Sending the odd byte made SQL Server
    /// reject the stream with 8028. A value split part-way through a code unit
    /// is still reassembled, and an odd total warns `01000` naming the
    /// parameter (msodbcsql `feature/DriverBugFixes`, PR 9159).
    #[test]
    fn a_streamed_wide_value_sends_only_whole_code_units() {
        use crate::api::exports::{SQLBindParameter, SQLExecDirectW, SQLParamData, SQLPutData};
        use crate::api::odbc_types::{
            SQL_C_WCHAR, SQL_DATA_AT_EXEC, SQL_NTS, SQL_PARAM_INPUT, SQL_SS_XML, SQL_SUCCESS,
            SQL_WVARCHAR, SqlSmallInt,
        };
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens_capturing};

        let abc: Vec<u8> = "abc".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let ab = &abc[..4];
        let cases: [(&[usize], &[u8]); 4] = [
            (&[5], ab),
            (&[3, 2], ab),
            (&[1, 1, 1, 1, 1], ab),
            (&[3, 3], &abc),
        ];
        // xml streams the same untranscoded UTF-16, after the byte-order mark the
        // driver normalizes it to.
        let targets: [(SqlSmallInt, usize, &[u8]); 3] = [
            (SQL_WVARCHAR, 0, &[]),
            (SQL_WVARCHAR, 10, &[]),
            (SQL_SS_XML, 0, &[0xFF, 0xFE]),
        ];
        for (sql_type, column_size, prefix) in targets {
            for (pieces, expected) in cases {
                let h = TestHandles::with_env_dbc_stmt();
                h.mark_dbc_connected();
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                let (client, sent) = tds_client_from_tokens_capturing(vec![done_no_more()]);
                stmt.parent_dbc()
                    .inner
                    .lock()
                    .unwrap()
                    .wire
                    .put_client_for_test(client);
                let mut parameter_token = 0u8;
                let mut indicator = SQL_DATA_AT_EXEC;
                assert_eq!(
                    unsafe {
                        SQLBindParameter(
                            h.stmt,
                            1,
                            SQL_PARAM_INPUT,
                            SQL_C_WCHAR,
                            sql_type,
                            column_size,
                            0,
                            (&raw mut parameter_token).cast(),
                            0,
                            &mut indicator,
                        )
                    },
                    SQL_SUCCESS
                );
                let sql: Vec<u16> = "SELECT ?".encode_utf16().chain([0]).collect();
                assert_eq!(
                    unsafe { SQLExecDirectW(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
                    SQL_NEED_DATA
                );
                let mut token = std::ptr::null_mut();
                assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
                let mut offset = 0;
                for &piece in pieces {
                    let mut bytes = abc[offset..offset + piece].to_vec();
                    offset += piece;
                    assert_eq!(
                        unsafe { SQLPutData(h.stmt, bytes.as_mut_ptr().cast(), piece as SqlLen) },
                        SQL_SUCCESS
                    );
                }
                let total: usize = pieces.iter().sum();
                assert_eq!(
                    unsafe { SQLParamData(h.stmt, &mut token) },
                    if total % 2 == 1 {
                        SQL_SUCCESS_WITH_INFO
                    } else {
                        SQL_SUCCESS
                    },
                    "{sql_type} column size {column_size}, pieces {pieces:?}: {:?}",
                    stmt.inner.lock().unwrap().diag_records
                );
                assert_eq!(
                    odd_wide_warnings(stmt),
                    if total % 2 == 1 { vec![(1, 1)] } else { vec![] },
                    "{sql_type} column size {column_size}, pieces {pieces:?}"
                );
                assert_eq!(
                    streamed_wide_payload(&sent.lock().unwrap()),
                    [prefix, expected].concat(),
                    "{sql_type} column size {column_size}, pieces {pieces:?}"
                );
            }
        }
    }

    /// `(row, parameter)` of each odd-length `SQL_C_WCHAR` warning on the
    /// statement, in the order `SQLGetDiagRec` reads them.
    fn odd_wide_warnings(stmt: &StmtHandle) -> Vec<(SqlLen, SqlInteger)> {
        let mut state = stmt.inner.lock().unwrap();
        crate::error::sort_diagnostics(&mut state);
        state
            .diag_records
            .iter()
            .filter(|record| {
                record.sql_state == *b"01000" && record.message.ends_with(WARN_ODD_WIDE_INPUT.text)
            })
            .map(|record| (record.position.row, record.position.column))
            .collect()
    }

    /// Runs `SELECT ?, ?, ...` with every value `SQL_C_WCHAR` at execution in
    /// one piece, against a scripted server answering with `tokens`. Returns
    /// the code of each `SQLParamData` that closes a value.
    fn execute_wide_at_exec(
        h: &TestHandles,
        values: &[(crate::api::odbc_types::SqlSmallInt, &[u8])],
        tokens: Vec<mssql_tds::test_client_support::ScriptedToken>,
    ) -> Vec<SqlReturn> {
        use crate::api::exports::{SQLBindParameter, SQLExecDirectW, SQLParamData, SQLPutData};
        use crate::api::odbc_types::{SQL_DATA_AT_EXEC, SQL_NTS, SQL_PARAM_INPUT};
        use mssql_tds::test_client_support::tds_client_from_tokens;

        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.parent_dbc()
            .inner
            .lock()
            .unwrap()
            .wire
            .put_client_for_test(tds_client_from_tokens(tokens));
        let mut parameter_tokens = vec![0u8; values.len()];
        let mut indicators = vec![SQL_DATA_AT_EXEC; values.len()];
        for (i, &(sql_type, _)) in values.iter().enumerate() {
            assert_eq!(
                unsafe {
                    SQLBindParameter(
                        h.stmt,
                        u16::try_from(i + 1).unwrap(),
                        SQL_PARAM_INPUT,
                        SQL_C_WCHAR,
                        sql_type,
                        10,
                        0,
                        (&raw mut parameter_tokens[i]).cast(),
                        0,
                        &mut indicators[i],
                    )
                },
                SQL_SUCCESS
            );
        }
        let markers = vec!["?"; values.len()].join(", ");
        let sql: Vec<u16> = format!("SELECT {markers}")
            .encode_utf16()
            .chain([0])
            .collect();
        assert_eq!(
            unsafe { SQLExecDirectW(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_NEED_DATA
        );
        let mut token = std::ptr::null_mut();
        assert_eq!(unsafe { SQLParamData(h.stmt, &mut token) }, SQL_NEED_DATA);
        let mut codes = Vec::new();
        for &(_, value) in values {
            let mut bytes = value.to_vec();
            assert_eq!(
                unsafe {
                    SQLPutData(
                        h.stmt,
                        bytes.as_mut_ptr().cast(),
                        SqlLen::try_from(bytes.len()).unwrap(),
                    )
                },
                SQL_SUCCESS
            );
            codes.push(unsafe { SQLParamData(h.stmt, &mut token) });
        }
        codes
    }

    /// Each odd-length value gets its own warning naming its parameter, posted
    /// only by the call that runs the statement, whether the value streams or
    /// is collected for a fixed-length target. msodbcsql `feature/DriverBugFixes`
    /// (PR 9159, `EachOddValueIsNamedByItsParameter`).
    #[test]
    fn each_odd_wide_value_warns_naming_its_parameter() {
        use crate::api::odbc_types::{SQL_WCHAR, SQL_WVARCHAR};
        use mssql_tds::test_client_support::done_no_more;

        let even: Vec<u8> = "ab".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let odd = [even.as_slice(), b"c"].concat();
        for first_type in [SQL_WVARCHAR, SQL_WCHAR] {
            for (first_odd, second_odd) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let h = TestHandles::with_env_dbc_stmt();
                let pick = |is_odd: bool| {
                    if is_odd {
                        odd.as_slice()
                    } else {
                        even.as_slice()
                    }
                };
                let codes = execute_wide_at_exec(
                    &h,
                    &[
                        (first_type, pick(first_odd)),
                        (SQL_WVARCHAR, pick(second_odd)),
                    ],
                    vec![done_no_more()],
                );
                let expected: Vec<(SqlLen, SqlInteger)> = [(first_odd, 1), (second_odd, 2)]
                    .into_iter()
                    .filter_map(|(is_odd, parameter)| is_odd.then_some((1, parameter)))
                    .collect();
                let case = format!("{first_type} {first_odd} {second_odd}");
                assert_eq!(
                    codes,
                    [
                        SQL_NEED_DATA,
                        if expected.is_empty() {
                            SQL_SUCCESS
                        } else {
                            SQL_SUCCESS_WITH_INFO
                        }
                    ],
                    "{case}"
                );
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                assert_eq!(odd_wide_warnings(stmt), expected, "{case}");
                assert!(
                    stmt.inner.lock().unwrap().odd_wide_params.is_empty(),
                    "{case}"
                );
            }
        }
    }

    /// A server message keeps its place ahead of the warning, and a statement
    /// the server fails reports only its errors (`PostOddWideInput`).
    #[test]
    fn odd_wide_warning_follows_the_statement_outcome() {
        use crate::api::odbc_types::SQL_WVARCHAR;
        use mssql_tds::test_client_support::{done_no_more, info, sql_error};

        let odd: Vec<u8> = "ab"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .chain(*b"c")
            .collect();

        let h = TestHandles::with_env_dbc_stmt();
        let codes = execute_wide_at_exec(
            &h,
            &[(SQL_WVARCHAR, &odd)],
            vec![info(5701, 10, "context"), done_no_more()],
        );
        assert_eq!(codes, [SQL_SUCCESS_WITH_INFO]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let states: Vec<_> = {
            let mut state = stmt.inner.lock().unwrap();
            crate::error::sort_diagnostics(&mut state);
            state
                .diag_records
                .iter()
                .map(|record| (record.native_error, record.position.column))
                .collect()
        };
        assert_eq!(states, [(5701, -1), (0, 1)]);

        let h = TestHandles::with_env_dbc_stmt();
        let codes = execute_wide_at_exec(
            &h,
            &[(SQL_WVARCHAR, &odd)],
            vec![sql_error(50000, 16, "failed"), done_no_more()],
        );
        assert_eq!(codes, [SQL_ERROR]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(odd_wide_warnings(stmt).is_empty());
        assert!(stmt.inner.lock().unwrap().odd_wide_params.is_empty());
    }

    /// A sequence abandoned after closing an odd value (`SQLCancel`,
    /// `SQLFreeStmt`) leaves its parameter noted; the next execution starts
    /// without it, as msodbcsql's `ClearOddWideInput` does. A streamed first
    /// parameter parks through `park_dae_client`, a collected one through
    /// `park_deferred_dae`.
    #[test]
    fn a_new_sequence_drops_warnings_noted_by_an_abandoned_one() {
        use crate::api::odbc_types::{SQL_WCHAR, SQL_WVARCHAR};
        use mssql_tds::test_client_support::done_no_more;

        let even: Vec<u8> = "ab".encode_utf16().flat_map(u16::to_le_bytes).collect();
        for sql_type in [SQL_WVARCHAR, SQL_WCHAR] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt.inner.lock().unwrap().odd_wide_params = vec![1];
            let codes = execute_wide_at_exec(&h, &[(sql_type, &even)], vec![done_no_more()]);
            assert_eq!(codes, [SQL_SUCCESS], "{sql_type}");
            assert!(odd_wide_warnings(stmt).is_empty(), "{sql_type}");
        }
    }

    /// A transcoded value warns as well: msodbcsql judges the application's
    /// bytes, whatever the target (measured: `varchar` stores `ab` and warns).
    #[test]
    fn an_odd_value_for_a_narrow_target_warns() {
        use crate::api::odbc_types::{SQL_LONGVARCHAR, SQL_VARCHAR};
        use mssql_tds::test_client_support::done_no_more;

        let odd: Vec<u8> = "ab"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .chain(*b"c")
            .collect();
        for sql_type in [SQL_VARCHAR, SQL_LONGVARCHAR] {
            let h = TestHandles::with_env_dbc_stmt();
            let codes = execute_wide_at_exec(&h, &[(sql_type, &odd)], vec![done_no_more()]);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            assert!(
                stmt.inner.lock().unwrap().dae.is_none(),
                "{sql_type}: the sequence ran"
            );
            assert_eq!(codes, [SQL_SUCCESS_WITH_INFO], "{sql_type}");
            assert_eq!(odd_wide_warnings(stmt), vec![(1, 1)], "{sql_type}");
        }
    }

    /// A cancellation that lands after the last read fails the call, which then
    /// reports only its errors: the warnings posted before it are withdrawn
    /// while the call still holds the statement.
    #[test]
    fn a_late_cancellation_withdraws_the_odd_wide_warning() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        use std::time::{Duration, Instant};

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
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
        });
        assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        stmt.inner.lock().unwrap().odd_wide_params = vec![1];

        let operation = stmt.begin_operation().unwrap();
        let raw = h.stmt as usize;
        let rc = std::thread::scope(|scope| {
            let cancel = scope.spawn(move || unsafe { crate::api::SQLCancel(raw as SqlHandle) });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !stmt.cancellation_state_for_test().1 {
                assert!(Instant::now() < deadline, "cancel did not signal");
                std::thread::yield_now();
            }
            let rc = finish_param_data(operation, stmt, h.stmt, SQL_SUCCESS);
            assert_eq!(SQL_SUCCESS, cancel.join().unwrap());
            rc
        });

        assert_eq!(rc, SQL_ERROR);
        assert!(odd_wide_warnings(stmt).is_empty());
        let state = stmt.inner.lock().unwrap();
        assert!(state.odd_wide_params.is_empty());
        assert_eq!(state.diag_records.last().unwrap().sql_state, *b"HY008");
    }

    /// The warnings cannot be posted from a poisoned statement, so the call fails.
    #[test]
    fn odd_wide_warnings_fail_the_call_on_a_poisoned_statement() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().odd_wide_params = vec![1];
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = stmt.inner.lock().unwrap();
            panic!("poison the stmt lock");
        }));
        let posted = post_odd_wide_input_warnings(stmt, SQL_SUCCESS);
        let needing_data = post_odd_wide_input_warnings(stmt, SQL_NEED_DATA);
        stmt.inner.clear_poison();
        assert_eq!(posted, SQL_ERROR);
        assert_eq!(
            needing_data, SQL_NEED_DATA,
            "a call still needing data does not touch the statement"
        );
    }

    /// msodbcsql's `PostOddWideInput`: a call still needing data or executing
    /// keeps the warnings, a failed one drops them, and only `SQL_SUCCESS`
    /// changes code.
    #[test]
    fn odd_wide_warnings_post_by_return_code() {
        use crate::api::odbc_types::{SQL_NO_DATA, SQL_PARAM_DATA_AVAILABLE};

        for (rc, expected_rc, posts, keeps) in [
            (SQL_SUCCESS, SQL_SUCCESS_WITH_INFO, true, false),
            (SQL_SUCCESS_WITH_INFO, SQL_SUCCESS_WITH_INFO, true, false),
            (SQL_NO_DATA, SQL_NO_DATA, true, false),
            (
                SQL_PARAM_DATA_AVAILABLE,
                SQL_PARAM_DATA_AVAILABLE,
                true,
                false,
            ),
            (SQL_ERROR, SQL_ERROR, false, false),
            (SQL_NEED_DATA, SQL_NEED_DATA, false, true),
            (SQL_STILL_EXECUTING, SQL_STILL_EXECUTING, false, true),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt.inner.lock().unwrap().odd_wide_params = vec![1, 3];
            assert_eq!(post_odd_wide_input_warnings(stmt, rc), expected_rc, "{rc}");
            assert_eq!(
                odd_wide_warnings(stmt),
                if posts { vec![(1, 1), (1, 3)] } else { vec![] },
                "{rc}"
            );
            assert_eq!(
                stmt.inner.lock().unwrap().odd_wide_params,
                if keeps { vec![1, 3] } else { vec![] },
                "{rc}"
            );
        }
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_eq!(post_odd_wide_input_warnings(stmt, SQL_SUCCESS), SQL_SUCCESS);
    }
}
