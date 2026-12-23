// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of `SQLPutData` — supplies a data chunk for the
//! currently-open data-at-execution parameter.
//!
//! This function is called zero or more times between consecutive
//! `SQLParamData` calls.  Each call appends bytes to the streaming PLP value
//! on the TDS wire.  A `strlen_or_ind` of `SQL_NULL_DATA` marks the entire
//! parameter as SQL `NULL` (no chunks); any other valid value is a byte count
//! for `data_ptr`. For a TVP row-control token, the sentinel pointer `1` with
//! a positive `strlen_or_ind` declares that many rows in the current batch;
//! null with zero ends the table, and `SQL_DEFAULT_PARAM` on the first
//! row-control token declares an empty table.

use std::borrow::Cow;
use std::mem::size_of;

use tracing::{debug, error};

use super::exec_common::{abort_dae_with_diag, fail_with_tds, return_client_idle};
use super::sqlstate::*;
use crate::api::odbc_types::{
    SQL_C_CHAR, SQL_C_WCHAR, SQL_DEFAULT_PARAM, SQL_ERROR, SQL_INVALID_HANDLE, SQL_NTS,
    SQL_NULL_DATA, SQL_SS_JSON, SQL_SUCCESS, SqlHandle, SqlLen, SqlPointer, SqlReturn,
};
use crate::conversion::param_convert::{reserve_dae_buffer, whole_wide_units};
use crate::error::{free_errors, post_sql_error};
use crate::handles::stmt::{DaeTarget, TvpBatchStageError};
use crate::handles::{HandleType, StmtHandle, handle_from_raw};

/// Supplies a data chunk for the current data-at-execution parameter.
///
/// # Safety
/// - `statement_handle` must be a valid `STMT` handle allocated by
///   `SQLAllocHandle`.
/// - `data_ptr`, when `strlen_or_ind` is a positive byte count, must be
///   readable for that many bytes and must remain valid for the duration of
///   this call, except for a TVP row-control token, where pointer `1` is a
///   sentinel and the length is the row count.
/// - `data_ptr`, when `strlen_or_ind` is `SQL_NTS`, must be non-null and
///   NUL-terminated within an allocation it owns: the terminator search
///   reads potentially unaligned `u16` units for `SQL_C_WCHAR` and `u8` units
///   otherwise, and runs off the end of the allocation if no terminator is
///   present.
pub(crate) unsafe fn sql_put_data(
    statement_handle: SqlHandle,
    data_ptr: SqlPointer,
    strlen_or_ind: SqlLen,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLPutData",
        statement_handle,
        debug!(
            ?statement_handle,
            ?data_ptr,
            strlen_or_ind,
            "SQLPutData called"
        ),
        unsafe { sql_put_data_impl(statement_handle, data_ptr, strlen_or_ind) }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`. For a
/// positive byte count, `data_ptr` must be readable for that many bytes,
/// except for a TVP row-control token, where pointer `1` is a sentinel and the
/// count is the number of rows. For `SQL_NTS`, it must be non-null and readable
/// through a NUL terminator as the bound C type.
unsafe fn sql_put_data_impl(
    statement_handle: SqlHandle,
    data_ptr: SqlPointer,
    strlen_or_ind: SqlLen,
) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLPutData: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(
        stmt.object_type,
        HandleType::Stmt,
        "SQLPutData: handle is not a STMT"
    );

    unsafe { sql_put_data_safe(statement_handle, stmt, data_ptr, strlen_or_ind) }
}

/// # Safety
/// `data_ptr` must be non-null and point to an allocation readable through a
/// NUL terminator. The allocation is read as potentially unaligned `u16` units
/// when `c_type` is `SQL_C_WCHAR`, and as `u8` units otherwise.
unsafe fn nts_byte_count(data_ptr: SqlPointer, c_type: i16) -> usize {
    if c_type == SQL_C_WCHAR {
        let ptr = data_ptr as *const u16;
        let mut units = 0usize;
        while unsafe { ptr.add(units).read_unaligned() } != 0 {
            units += 1;
        }
        units * std::mem::size_of::<u16>()
    } else {
        let ptr = data_ptr as *const u8;
        let mut bytes = 0usize;
        while unsafe { *ptr.add(bytes) } != 0 {
            bytes += 1;
        }
        bytes
    }
}

/// # Safety
/// `statement_handle` must identify the live `stmt`. For a positive
/// byte count, `data_ptr` must be readable for that many bytes, except for a
/// TVP row-control token, where pointer `1` is a sentinel and the count is the
/// number of rows. For `SQL_NTS`, it must be non-null and readable through a
/// NUL terminator as the currently bound C type.
unsafe fn sql_put_data_safe(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    data_ptr: SqlPointer,
    strlen_or_ind: SqlLen,
) -> SqlReturn {
    let operation = match stmt.begin_operation() {
        Ok(operation) => operation,
        Err(rc) => return rc,
    };
    let rc = unsafe { sql_put_data_operation(statement_handle, stmt, data_ptr, strlen_or_ind) };
    super::exec_common::finish_operation(operation, stmt, statement_handle, rc)
}

/// # Safety
/// The handle and application buffer satisfy `sql_put_data_safe`'s contract.
unsafe fn sql_put_data_operation(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    data_ptr: SqlPointer,
    strlen_or_ind: SqlLen,
) -> SqlReturn {
    let dbc = stmt.parent_dbc();

    // ── Validate state ──────────────────────────────────────────────────────
    {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLPutData: stmt mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut stmt_state);

        // A parameter is only open once `SQLParamData` has handed the
        // application its token; calling before that is invalid sequencing.
        if stmt_state
            .dae
            .as_ref()
            .is_none_or(|dae| dae.cursor.is_none())
        {
            error!("SQLPutData: called outside an open data-at-execution parameter (HY010)");
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return SQL_ERROR;
        }
    }

    let tvp_row_control = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLPutData: stmt mutex poisoned checking TVP row control");
            return SQL_ERROR;
        };
        let (target, call_in_flight, put_data_called) = {
            let Some(dae) = stmt_state.dae.as_ref() else {
                error!("SQLPutData: DAE sequence ended before TVP row control");
                return SQL_ERROR;
            };
            (
                dae.current_param().map(|param| param.target),
                dae.call_in_flight(),
                dae.progress.put_data_called,
            )
        };
        match target {
            Some(DaeTarget::TvpRowControl {
                tvp_index,
                row_index,
            }) => {
                if call_in_flight {
                    error!("SQLPutData: DAE sequence is in use by another call");
                    post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                    return SQL_ERROR;
                }
                if put_data_called {
                    drop(stmt_state);
                    error!("SQLPutData: multiple writes to a TVP row-control token");
                    return abort_dae_with_diag(dbc, stmt, statement_handle, ERR_FUNCTION_SEQUENCE);
                }
                let batch_count = if row_index == 0 && strlen_or_ind == SQL_DEFAULT_PARAM {
                    Some(0)
                } else if data_ptr as usize == 1 && strlen_or_ind > 0 {
                    usize::try_from(strlen_or_ind).ok()
                } else if data_ptr.is_null() && strlen_or_ind == 0 {
                    Some(0)
                } else {
                    error!("SQLPutData: invalid TVP row-control marker");
                    post_diag(&mut stmt_state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
                    return SQL_ERROR;
                };
                let Some(batch_count) = batch_count else {
                    error!("SQLPutData: TVP row batch count is not representable");
                    post_diag(&mut stmt_state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
                    return SQL_ERROR;
                };
                let Some(dae) = stmt_state.dae.as_mut() else {
                    error!("SQLPutData: DAE sequence vanished extending TVP row batch");
                    return SQL_ERROR;
                };
                if let Err(stage_error) = dae.stage_tvp_batch(tvp_index, row_index, batch_count) {
                    match stage_error {
                        TvpBatchStageError::CapacityExceeded | TvpBatchStageError::Overflow => {
                            error!("SQLPutData: TVP row count exceeds the bound capacity");
                            post_diag(&mut stmt_state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
                        }
                        TvpBatchStageError::MemoryAllocation => {
                            error!("SQLPutData: failed to extend TVP row batch tokens");
                            post_diag(&mut stmt_state, ERR_MEMORY_ALLOCATION);
                        }
                        TvpBatchStageError::InvalidState => {
                            error!("SQLPutData: failed to extend TVP row batch tokens");
                            post_sql_error(
                                &mut stmt_state,
                                SQLSTATE_HY000,
                                0,
                                "Internal error extending table-valued parameter data-at-execution batch",
                            );
                        }
                    }
                    return SQL_ERROR;
                }
                dae.progress.put_data_called = true;
                dae.progress.tvp_row_batch_count = Some(batch_count);
                true
            }
            _ => false,
        }
    };
    if tvp_row_control {
        return SQL_SUCCESS;
    }

    let is_null_put = strlen_or_ind == SQL_NULL_DATA || (data_ptr.is_null() && strlen_or_ind == 0);

    // ── Null data: mark the parameter as SQL NULL ───────────────────────────
    if is_null_put {
        // A parameter that already received a value contribution cannot become
        // NULL. Any prior `SQLPutData` in this window supplied a present value —
        // including a zero-length one, which commits the parameter to empty
        // rather than NULL — so the test is whether a chunk call happened at
        // all, not whether it carried bytes.
        {
            let Ok(stmt_state) = stmt.inner.lock() else {
                error!("SQLPutData: stmt mutex poisoned checking null concatenation");
                return SQL_ERROR;
            };
            if stmt_state
                .dae
                .as_ref()
                .is_some_and(|dae| dae.progress.put_data_called)
            {
                drop(stmt_state);
                error!("SQLPutData: SQL_NULL_DATA after a value contribution (HY020)");
                return abort_dae_with_diag(
                    dbc,
                    stmt,
                    statement_handle,
                    ERR_ATTEMPT_TO_CONCATENATE_NULL,
                );
            }
        }

        // A collected value has no open request position to signal NULL on: the
        // flag is recorded and `SQLParamData` builds a typed NULL from it,
        // exactly as a materialized parameter with a `SQL_NULL_DATA` indicator
        // produces one.
        {
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLPutData: stmt mutex poisoned marking a buffered parameter NULL");
                return SQL_ERROR;
            };
            if let Some(dae) = stmt_state.dae.as_mut()
                && dae.current_collects()
            {
                if dae.call_in_flight() {
                    error!("SQLPutData: DAE sequence is in use by another call");
                    post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                    return SQL_ERROR;
                }
                dae.progress.put_data_called = true;
                dae.progress.is_null = true;
                return SQL_SUCCESS;
            }
        }

        let write_result = {
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLPutData: stmt mutex poisoned taking the DAE client for a null write");
                return SQL_ERROR;
            };
            // Taken rather than borrowed so the failure arm can move the client
            // into the error path without a second lookup that would have to be
            // unwrapped: a panic here would poison this mutex and strand the
            // parked client.
            let checked_out = stmt_state.dae.as_mut().and_then(|dae| {
                // Checked out before the progress flags move. If the client is
                // unavailable nothing is written, and a rejected call must not
                // leave the parameter marked NULL — same contract as the
                // byte-total guards below.
                let client = dae.checkout_client()?;
                dae.progress.put_data_called = true;
                dae.progress.is_null = true;
                Some(client)
            });
            let Some(mut client) = checked_out else {
                error!("SQLPutData: DAE client is unavailable — internal state corruption");
                post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                return SQL_ERROR;
            };
            match client.write_streamed_null() {
                Ok(()) => {
                    if let Some(dae) = stmt_state.dae.as_mut() {
                        dae.return_client(client);
                    }
                    Ok(())
                }
                Err(error) => {
                    // If the null write fails, end the sequence and carry the
                    // client out to the error path.
                    let parked = stmt_state.take_dae();
                    debug_assert!(parked.is_none(), "the client was checked out above");
                    stmt_state.clear_state(crate::handles::stmt::STMT_STATE_EXEC_STARTED);
                    Err((client, error))
                }
            }
        };

        return match write_result {
            Ok(()) => SQL_SUCCESS,
            Err((mut client, e)) => {
                error!(%e, "SQLPutData: write_streamed_null failed");
                // Not every rejection tears the stream down — a sequencing
                // error re-parks the message and leaves the write active. The
                // client is about to go back to the idle pool, so discard any
                // half-written request first; this is a no-op once the stream
                // has already aborted itself.
                dbc.runtime.block_on(client.cancel_streamed_write());
                fail_with_tds(dbc, stmt, statement_handle, client, &e)
            }
        };
    }

    // Vector DAE copies the external array now, before the application can release it.
    {
        let Ok(state) = stmt.inner.lock() else {
            error!("SQLPutData: stmt mutex poisoned reading vector binding");
            return SQL_ERROR;
        };
        let vector_binding = state
            .dae
            .as_ref()
            .and_then(|dae| dae.current_param())
            .is_some_and(|param| {
                param.binding.sql_type == crate::api::odbc_types::SQL_SS_VECTOR
                    && matches!(
                        param.binding.c_type,
                        crate::api::odbc_types::SQL_C_SS_VECTOR
                            | crate::api::odbc_types::SQL_C_BINARY
                    )
            });
        if vector_binding {
            return unsafe {
                put_vector_contribution(stmt, statement_handle, data_ptr, strlen_or_ind, state)
            };
        }
    }

    // ── Positive (or zero) length: stream the bytes ─────────────────────────
    let byte_count = if strlen_or_ind == SQL_NTS as SqlLen {
        if data_ptr.is_null() {
            error!("SQLPutData: SQL_NTS with null data pointer");
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                post_diag(&mut stmt_state, ERR_INVALID_NULL_POINTER);
            }
            return SQL_ERROR;
        }
        let c_type = {
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLPutData: stmt mutex poisoned resolving current C type");
                return SQL_ERROR;
            };
            // Sizing an SQL_NTS chunk needs the parameter's bound C type, and
            // there is no safe default: 0 is not "unknown" but a value that
            // scans the buffer for a single terminating byte, so a lost
            // SQL_C_WCHAR binding would silently stream one byte of a wide
            // string. `dae_current_c_type()` reads the `DaeParam` snapshot
            // taken at execute time, so `SQLFreeStmt(SQL_RESET_PARAMS)`
            // clearing `bound_params` mid-sequence no longer reaches this
            // guard at all (`nts_uses_the_snapshotted_c_type_with_bound_params_cleared`
            // asserts that). What remains reachable here is no current
            // parameter -- the sequence ended or never had one -- so refuse
            // rather than guess.
            let Some(c_type) = stmt_state.dae_current_c_type() else {
                error!("SQLPutData: open data-at-execution parameter has no snapshotted C type");
                post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                return SQL_ERROR;
            };
            c_type
        };
        unsafe { nts_byte_count(data_ptr, c_type) }
    } else if strlen_or_ind < 0 {
        // Negative values other than SQL_NULL_DATA are invalid for input.
        error!("SQLPutData: invalid strlen_or_ind {strlen_or_ind}");
        if let Ok(mut stmt_state) = stmt.inner.lock() {
            post_diag(&mut stmt_state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
        }
        return SQL_ERROR;
    } else {
        strlen_or_ind as usize
    };

    // (NULL, 0) and SQL_NULL_DATA are the only legal null-pointer forms and
    // both returned above, so a null pointer with bytes to send would reach
    // `from_raw_parts(null, n)`. That is undefined behavior in Rust before a
    // single byte is read, so it cannot be left to the driver manager the way
    // msodbcsql does. Checked ahead of the counters below: a rejected call must
    // not move the parameter's byte total.
    if data_ptr.is_null() && byte_count > 0 {
        error!("SQLPutData: null data pointer with length {strlen_or_ind} (HY009)");
        if let Ok(mut stmt_state) = stmt.inner.lock() {
            post_diag(&mut stmt_state, ERR_INVALID_NULL_POINTER);
        }
        return SQL_ERROR;
    }

    // The client is checked out in the same lock as the counter update, and
    // before it, so a call that cannot write leaves the parameter's byte total
    // where it was. A zero-length chunk writes nothing and needs no client.
    //
    // `chunk_had_loss` records a character the narrow target's code page could
    // not hold. The materialized path carries that on the message and reports it
    // at execute; a streamed chunk goes straight to the wire, so it is reported
    // from here instead (AB#47598).
    let mut chunk_had_loss = false;
    let checked_out = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLPutData: stmt mutex poisoned updating DAE byte count");
            return SQL_ERROR;
        };
        let Some(dae) = stmt_state.dae.as_mut() else {
            error!("SQLPutData: DAE sequence ended between locks");
            return SQL_ERROR;
        };
        // The parameter was already signalled NULL; appending data to it is the
        // mirror of the guard above.
        if dae.progress.is_null {
            drop(stmt_state);
            error!("SQLPutData: data chunk after SQL_NULL_DATA (HY020)");
            return abort_dae_with_diag(
                dbc,
                stmt,
                statement_handle,
                ERR_ATTEMPT_TO_CONCATENATE_NULL,
            );
        }
        // Native sqlccmd.cpp::PutParamData counts cbDataAppGiven before
        // ValidatePutDataLength floors WCHAR contributions to whole units.
        let app_total = dae.progress.bytes_sent.saturating_add(byte_count);
        let byte_count = if dae.current_param().is_some_and(|param| {
            matches!(param.target, DaeTarget::TvpCell { .. })
                && param.binding.sql_type == SQL_SS_JSON
                && param.binding.c_type == SQL_C_WCHAR
        }) {
            byte_count & !1
        } else {
            byte_count
        };
        if let Some(expected) = dae.current_param().and_then(|param| param.expected_len)
            && app_total > expected
        {
            drop(stmt_state);
            error!("SQLPutData: DAE data exceeds SQL_LEN_DATA_AT_EXEC length");
            return abort_dae_with_diag(dbc, stmt, statement_handle, ERR_DAE_LENGTH_MISMATCH);
        }

        let will_buffer = dae.current_collects();
        if dae.current_param().is_none() {
            error!("SQLPutData: no open data-at-execution parameter");
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return SQL_ERROR;
        }

        // `SQL_DATA_AT_EXEC` declares no total, so nothing bounds how large a
        // chunk can claim to be, and every allocation that follows --
        // `extend_from_slice` on the accumulator, the conversion buffer inside
        // `DaeTranscode::push` -- allocates infallibly and would abort the whole
        // host process on a failure it cannot report. `try_reserve` turns that
        // into a diagnostic the application can act on instead. Checked against
        // `byte_count` directly and before the slice below is built, so a length
        // this process could never satisfy never has to construct a slice
        // claiming that many bytes are valid just to read its length back out,
        // and before any client is checked out, so an unsatisfiable reservation
        // abandons the sequence the way the `is_null` and `expected_len` guards
        // above do rather than looking like the retriable "something else holds
        // this sequence" failure further down.
        //
        // Reserved on the vector the chosen path eventually grows: `buffer` for
        // a value converted whole at close, `carry` for one converted on the way
        // out, and `unit_carry` for an untranscoded stream. A bounded path also
        // probes `unit_carry`, because `fit_chunk` joins the chunk there before
        // the eventual destination is touched.
        let has_transcode = dae
            .current_param()
            .and_then(|param| param.transcode)
            .is_some();
        let length_limit = dae.current_param().and_then(|param| param.length_limit);
        let carries_partial_units = length_limit.is_some_and(|limit| limit.carries_partial_units());
        // An unbounded untranscoded wide stream goes to the wire as it arrives,
        // so it holds back a code unit the chunk ends part-way through itself.
        // A bounded one has `fit_chunk` do it; a transcoded one, the transcoder.
        let holds_wide_tail = !will_buffer
            && !has_transcode
            && length_limit.is_none()
            && dae
                .current_param()
                .is_some_and(|param| param.binding.c_type == SQL_C_WCHAR);
        let retains_across_calls = will_buffer || has_transcode || carries_partial_units;
        if byte_count > 0 {
            // Probed and released, since the held byte is all `unit_carry` keeps.
            let mut probe = Vec::new();
            let target = if will_buffer {
                &mut dae.progress.buffer
            } else if has_transcode {
                &mut dae.progress.carry
            } else if holds_wide_tail {
                &mut probe
            } else {
                // Grown by `fit_chunk` when a unit straddles chunks; otherwise
                // borrowed capacity, released just below.
                &mut dae.progress.unit_carry
            };
            if reserve_dae_buffer(target, byte_count).is_err() {
                drop(stmt_state);
                error!(
                    "SQLPutData: failed to reserve {byte_count} bytes for a data-at-execution value (HY001)"
                );
                return abort_dae_with_diag(dbc, stmt, statement_handle, ERR_MEMORY_ALLOCATION);
            }
            if length_limit.is_some()
                && !std::ptr::eq(target, &dae.progress.unit_carry)
                && reserve_dae_buffer(&mut dae.progress.unit_carry, byte_count).is_err()
            {
                drop(stmt_state);
                error!(
                    "SQLPutData: failed to reserve {byte_count} bytes for data-at-execution length fitting (HY001)"
                );
                return abort_dae_with_diag(dbc, stmt, statement_handle, ERR_MEMORY_ALLOCATION);
            }
            if !retains_across_calls && !holds_wide_tail {
                // Borrowed capacity only: release it so a passthrough stream
                // does not retain a buffer as large as its largest chunk.
                dae.progress.unit_carry = Vec::new();
            }
        }

        // Safety: the caller guarantees `data_ptr` is readable for `byte_count`
        // bytes; the null and zero cases returned above.
        let chunk: &[u8] = if byte_count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(data_ptr as *const u8, byte_count) }
        };

        let encoded_length_limit = dae
            .current_param()
            .and_then(|param| param.length_limit)
            .filter(|limit| limit.requires_encoded_input());
        if will_buffer && let Some(limit) = encoded_length_limit {
            if dae.call_in_flight() {
                error!("SQLPutData: DAE sequence is in use by another call");
                post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                return SQL_ERROR;
            }

            let measured = match dae.current_param().and_then(|param| param.transcode) {
                Some(transcode) => {
                    let mut carry = std::mem::take(&mut dae.progress.carry);
                    let output = transcode.push(&mut carry, chunk);
                    dae.progress.carry = carry;
                    output.bytes
                }
                None => chunk.to_vec(),
            };
            let mut no_carry = Vec::new();
            let retained_before = dae.progress.retained_units;
            let (kept, consumed) = match limit.fit_chunk(&mut no_carry, &measured, retained_before)
            {
                Ok(fitted) => fitted,
                Err(error) => {
                    drop(stmt_state);
                    return abort_dae_with_diag(dbc, stmt, statement_handle, error.diag());
                }
            };
            let Some(c_type) = dae.current_param().map(|param| param.binding.c_type) else {
                error!("SQLPutData: open data-at-execution parameter has no binding");
                post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                return SQL_ERROR;
            };
            dae.progress.buffer.extend_from_slice(chunk);
            let trimmed_spaces = measured.len().saturating_sub(kept.len());
            if trim_buffered_encoded_spaces(
                &mut dae.progress.buffer,
                c_type,
                trimmed_spaces,
                dae.progress.carry.len(),
            )
            .is_err()
            {
                drop(stmt_state);
                return abort_dae_with_diag(
                    dbc,
                    stmt,
                    statement_handle,
                    ERR_PARAM_STRING_TRUNCATION,
                );
            }
            dae.progress.bytes_sent = app_total;
            dae.progress.retained_units = retained_before.saturating_add(consumed);
            dae.progress.put_data_called = true;
            return SQL_SUCCESS;
        }

        // `ColumnSize` bounds the accumulated value, and it is applied here -
        // before the streamed/buffered split and against the *application*
        // buffer - exactly where msodbcsql applies `ValidatePutDataLength`
        // (`odbc/sqlccmd.cpp:4571`), so the `22001` lands on the `SQLPutData`
        // that overflows rather than at close (AB#47590).
        //
        // Measured against the *retained* running total, not the application's:
        // trimmed padding must not consume the declaration's budget. The two
        // totals are tracked separately because the declared-length promise
        // above counts what the application supplied.
        //
        // Counted in the bound's own unit, which is not always bytes -- a
        // `SQL_C_CHAR` buffer is measured in the UTF-16 units the materialized
        // path uses -- so the running total accumulates what `fit` reports
        // rather than the length of what it kept.
        let retained_before = dae.progress.retained_units;
        // A unit the chunk ended part-way through is carried into the next call
        // rather than measured or dropped: dropping it would shift every later
        // chunk off the application's code-unit grid and silently change the
        // value, and measuring it would misread a split pad unit as overflow.
        let limit = dae
            .current_param()
            .and_then(|param| param.length_limit)
            .filter(|limit| !limit.requires_encoded_input());
        let mut unit_carry = std::mem::take(&mut dae.progress.unit_carry);
        // `fit_chunk` consumes the carry it is handed, so the retriable failures
        // below can run after this call's realignment is already folded in.
        // Neither tears the sequence down, so an application may retry the same
        // chunk -- and a retry against an advanced `unit_carry` would re-join
        // bytes this call already took, prepending a stray leading byte with no
        // diagnostic. Keeping the entry state costs at most one unit.
        let unit_carry_restore = unit_carry.clone();
        let fitted: Cow<'_, [u8]>;
        let mut consumed: usize;
        match limit {
            Some(limit) => match limit.fit_chunk(&mut unit_carry, chunk, retained_before) {
                Ok((kept, used)) => {
                    fitted = Cow::Owned(kept);
                    consumed = used;
                }
                Err(e) => {
                    drop(stmt_state);
                    error!("SQLPutData: data-at-execution chunk fitting failed");
                    return abort_dae_with_diag(dbc, stmt, statement_handle, e.diag());
                }
            },
            None if holds_wide_tail => match whole_wide_units(&mut unit_carry, chunk) {
                Ok(whole) => {
                    consumed = whole.len();
                    fitted = whole;
                }
                Err(e) => {
                    drop(stmt_state);
                    error!("SQLPutData: holding back a partial wide code unit failed");
                    return abort_dae_with_diag(dbc, stmt, statement_handle, e.diag());
                }
            },
            None => {
                fitted = Cow::Borrowed(chunk);
                consumed = chunk.len();
            }
        }
        let Some(dae) = stmt_state.dae.as_mut() else {
            error!("SQLPutData: DAE sequence ended between locks");
            return SQL_ERROR;
        };
        dae.progress.unit_carry = unit_carry;

        // A buffered parameter never touches the wire here: it accumulates and
        // is converted whole when `SQLParamData` closes it. In a deferred
        // sequence there is no open request at all, so every parameter
        // accumulates, whatever its own plan says.
        if will_buffer {
            let Some(dae) = stmt_state.dae.as_mut() else {
                error!("SQLPutData: DAE sequence ended between locks");
                return SQL_ERROR;
            };
            // `SQLParamData` holds the client across the whole close, snapshots
            // this accumulator and advances the cursor. Appending while that is
            // in flight would land the chunk in the *next* parameter's buffer --
            // with `put_data_called` set on it -- and still report `SQL_SUCCESS`.
            // Checking the same in-flight flag the checkout raises gives the two
            // halves one mutual-exclusion signal without this branch needing a
            // client it never writes with.
            if dae.call_in_flight() {
                dae.progress.unit_carry = unit_carry_restore;
                error!("SQLPutData: DAE sequence is in use by another call");
                post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                return SQL_ERROR;
            }
            dae.progress.buffer.extend_from_slice(&fitted);
            dae.progress.bytes_sent = app_total;
            dae.progress.retained_units = retained_before.saturating_add(consumed);
            dae.progress.put_data_called = true;
            return SQL_SUCCESS;
        }

        // A transcoded stream converts on the way out, holding back a character
        // that this chunk ended part-way through. An untranscoded one is already
        // the wire's bytes, so it is forwarded borrowed.
        let transcode = dae.current_param().and_then(|param| param.transcode);
        // `push` consumes the carry it is handed, so the checkout below can fail
        // after the partial character it held is already gone -- and that
        // failure is the retriable "something else holds this sequence" one, so
        // the retry would decode the continuation bytes alone and emit U+FFFD.
        // The carry is at most one incomplete character, so keeping a copy
        // across the checkout costs a few bytes and makes the failure free of
        // side effects.
        let mut carry_restore: Option<Vec<u8>> = None;
        let mut outgoing: Cow<'_, [u8]> = match transcode {
            Some(transcode) => match stmt_state.dae.as_mut() {
                Some(dae) => {
                    let mut carry = std::mem::take(&mut dae.progress.carry);
                    carry_restore = Some(carry.clone());
                    let out = transcode.push(&mut carry, &fitted);
                    dae.progress.carry = carry;
                    chunk_had_loss = out.had_loss;
                    Cow::Owned(out.bytes)
                }
                None => {
                    error!("SQLPutData: DAE sequence ended between locks");
                    return SQL_ERROR;
                }
            },
            None => fitted,
        };

        if let Some(limit) = encoded_length_limit {
            let mut no_carry = Vec::new();
            match limit.fit_chunk(&mut no_carry, &outgoing, retained_before) {
                Ok((kept, used)) => {
                    outgoing = Cow::Owned(kept);
                    consumed = used;
                }
                Err(error) => {
                    drop(stmt_state);
                    return abort_dae_with_diag(dbc, stmt, statement_handle, error.diag());
                }
            }
        }
        let retained_total = retained_before.saturating_add(consumed);

        let client = if outgoing.is_empty() {
            None
        } else {
            match stmt_state
                .dae
                .as_mut()
                .and_then(|dae| dae.checkout_client())
            {
                Some(client) => Some(client),
                None => {
                    // Put the partial character and the realignment carry back,
                    // so a retry sees exactly the state this call found.
                    if let Some(dae) = stmt_state.dae.as_mut() {
                        if let Some(restore) = carry_restore {
                            dae.progress.carry = restore;
                        }
                        dae.progress.unit_carry = unit_carry_restore;
                    }
                    error!("SQLPutData: DAE client is unavailable — internal state corruption");
                    post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
                    return SQL_ERROR;
                }
            }
        };

        if let Some(dae) = stmt_state.dae.as_mut() {
            dae.progress.bytes_sent = app_total;
            dae.progress.retained_units = retained_total;
            dae.progress.put_data_called = true;
        }
        client.map(|client| (client, outgoing))
    };

    let Some((mut client, outgoing)) = checked_out else {
        // Zero-length chunk with a non-null pointer supplies an empty value, as
        // does one held entirely in the transcoder pending its continuation.
        // NULL/0 is handled above as SQL NULL to match msodbcsql. Such a chunk
        // wrote nothing, so it also substituted nothing.
        debug_assert!(!chunk_had_loss, "an empty chunk cannot have substituted");
        return SQL_SUCCESS;
    };

    // Reported once the statement completes rather than from this call: a
    // diagnostic posted here would be cleared by the next `SQLPutData` /
    // `SQLParamData` on the handle, so the application would never see it.
    if chunk_had_loss {
        client.note_code_page_conversion_loss();
    }

    let write_result = dbc.runtime.block_on(client.write_streamed_chunk(&outgoing));

    match write_result {
        Ok(()) => {
            let Ok(mut stmt_state) = stmt.inner.lock() else {
                error!("SQLPutData: stmt mutex poisoned returning the DAE client after a write");
                // Client is now floating — return it to idle to avoid a leak.
                dbc.runtime.block_on(client.cancel_streamed_write());
                return_client_idle(dbc, statement_handle, client);
                return SQL_ERROR;
            };
            match stmt_state.dae.as_mut() {
                Some(dae) => {
                    dae.return_client(client);
                    SQL_SUCCESS
                }
                None => {
                    error!("SQLPutData: DAE sequence ended while the client was checked out");
                    drop(stmt_state);
                    dbc.runtime.block_on(client.cancel_streamed_write());
                    return_client_idle(dbc, statement_handle, client);
                    SQL_ERROR
                }
            }
        }
        Err(e) => {
            // A mid-stream I/O failure aborts the write internally, but the
            // caller-error rejections (oversized chunk, no active parameter)
            // return before touching the stream and leave it active. Cancel
            // unconditionally so the client never re-enters the idle pool with
            // a half-written request parked on it; this is a no-op when the
            // stream already aborted.
            error!(%e, "SQLPutData: write_streamed_chunk failed");
            dbc.runtime.block_on(client.cancel_streamed_write());
            // `take_dae` restores the prepared plan under the same lock that
            // ends the sequence, so the statement is never observable as idle
            // but unprepared.
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                let parked = stmt_state.take_dae();
                debug_assert!(parked.is_none(), "the client is checked out by this call");
                stmt_state.clear_state(crate::handles::stmt::STMT_STATE_EXEC_STARTED);
            }
            fail_with_tds(dbc, stmt, statement_handle, client, &e)
        }
    }
}

fn trim_buffered_encoded_spaces(
    buffer: &mut Vec<u8>,
    c_type: i16,
    encoded_spaces: usize,
    carry_len: usize,
) -> Result<(), ()> {
    if encoded_spaces == 0 {
        return Ok(());
    }
    let source_bytes = match c_type {
        SQL_C_CHAR => encoded_spaces,
        SQL_C_WCHAR => encoded_spaces.saturating_mul(size_of::<u16>()),
        _ => return Err(()),
    };
    let completed_end = buffer.len().checked_sub(carry_len).ok_or(())?;
    let keep = completed_end.checked_sub(source_bytes).ok_or(())?;
    let is_padding = match c_type {
        SQL_C_CHAR => buffer[keep..completed_end].iter().all(|byte| *byte == b' '),
        SQL_C_WCHAR => buffer[keep..completed_end]
            .as_chunks::<{ size_of::<u16>() }>()
            .0
            .iter()
            .all(|unit| *unit == [b' ', 0]),
        _ => false,
    };
    if !is_padding {
        return Err(());
    }
    buffer.drain(keep..completed_end);
    Ok(())
}

/// # Safety
/// `data_ptr` must address the vector struct and external array supplied to SQLPutData.
unsafe fn put_vector_contribution(
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    data_ptr: SqlPointer,
    strlen_or_ind: SqlLen,
    mut state: std::sync::MutexGuard<'_, crate::handles::stmt::StmtState>,
) -> SqlReturn {
    let dbc = stmt.parent_dbc();
    let Some(dae) = state.dae.as_mut() else {
        post_diag(&mut state, ERR_FUNCTION_SEQUENCE);
        return SQL_ERROR;
    };
    if dae.call_in_flight() {
        post_diag(&mut state, ERR_FUNCTION_SEQUENCE);
        return SQL_ERROR;
    }
    if dae.progress.is_null {
        drop(state);
        return abort_dae_with_diag(dbc, stmt, statement_handle, ERR_ATTEMPT_TO_CONCATENATE_NULL);
    }
    // PutParamData checks the declared total before the pieces check
    // (sqlccmd.cpp:4539-4553), so overflow is 22026 rather than HY019.
    // A Driver Manager ends the sequence after either error, so the driver
    // ends it too (parity registry entry 54).
    if strlen_or_ind > 0
        && let Some(expected) = dae.current_param().and_then(|param| param.expected_len)
        && dae
            .progress
            .bytes_sent
            .saturating_add(strlen_or_ind.unsigned_abs())
            > expected
    {
        drop(state);
        return abort_dae_with_diag(dbc, stmt, statement_handle, ERR_DAE_LENGTH_MISMATCH);
    }
    if dae.progress.put_data_called {
        drop(state);
        return abort_dae_with_diag(
            dbc,
            stmt,
            statement_handle,
            ERR_NON_CHARACTER_DATA_IN_PIECES,
        );
    }
    // SAFETY: the SQLPutData contract supplies the readable struct and array.
    let header = match unsafe { crate::conversion::vector::read_header(data_ptr, strlen_or_ind) } {
        Ok(header) => header,
        Err(error) => {
            drop(state);
            return abort_dae_with_diag(dbc, stmt, statement_handle, error.diag());
        }
    };
    let byte_count = match usize::try_from(strlen_or_ind) {
        Ok(byte_count) => byte_count,
        Err(_) => {
            drop(state);
            return abort_dae_with_diag(dbc, stmt, statement_handle, ERR_VECTOR_BUFFER_SIZE);
        }
    };
    if let Err(error) = reserve_dae_buffer(&mut dae.progress.buffer, byte_count) {
        drop(state);
        return abort_dae_with_diag(dbc, stmt, statement_handle, error.diag());
    }
    let header_size = size_of::<crate::api::odbc_types::SqlSsVectorLayout>();
    dae.progress.buffer.resize(header_size, 0);
    // SAFETY: the buffer has room for the unaligned struct, with initialized padding.
    unsafe {
        crate::conversion::vector::write_header(
            dae.progress.buffer.as_mut_ptr().cast(),
            crate::api::odbc_types::SqlSsVectorLayout {
                dimensions: header.dimensions,
                base_type: header.base_type,
                data: std::ptr::null_mut(),
            },
        );
    }
    for index in 0..header.dimensions as usize {
        // SAFETY: read_header validated the external array's dimension contract.
        let value = unsafe { header.data.add(index).read_unaligned() };
        dae.progress.buffer.extend_from_slice(&value.to_ne_bytes());
    }
    dae.progress.bytes_sent = dae.progress.buffer.len();
    dae.progress.put_data_called = true;
    SQL_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::{SQL_C_CHAR, SQL_NULL_HANDLE, SQL_VARCHAR};
    use crate::handles::stmt::{DaeParam, DaeState, DaeTarget};
    use crate::test_support::TestHandles;

    /// A sequence with one parameter, already opened by `SQLParamData`.
    ///
    /// Bound narrow-to-narrow so `SQL_NTS` sizing has a single-byte C type to
    /// read, which is what `nts_uses_the_snapshotted_c_type_with_bound_params_cleared`
    /// checks the snapshot supplies.
    fn open_dae(expected_len: Option<usize>) -> DaeState {
        DaeState::for_test(
            vec![
                DaeParam::unbounded(0, std::ptr::null_mut(), expected_len)
                    .with_binding_types(SQL_C_CHAR, SQL_VARCHAR),
            ],
            Some(0),
        )
    }

    #[test]
    fn vector_dae_owns_external_elements_until_conversion() {
        use crate::api::odbc_types::{
            SQL_C_BINARY, SQL_C_SS_VECTOR, SQL_SS_VECTOR, SqlSsVectorLayout,
        };
        for c_type in [SQL_C_BINARY, SQL_C_SS_VECTOR] {
            for subtype in [0, 1] {
                let h = TestHandles::with_env_dbc_stmt();
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), None)
                    .with_binding_types(c_type, SQL_SS_VECTOR);
                param.set_buffered(true);
                stmt.inner.lock().unwrap().dae = Some(DaeState::for_test(vec![param], Some(0)));
                let length = crate::conversion::vector::buffer_size(3) as SqlLen;
                let mut elements = vec![1.0f32, -2.0, 3.5];
                let mut header = SqlSsVectorLayout {
                    dimensions: 3,
                    base_type: subtype,
                    data: elements.as_mut_ptr(),
                };
                assert_eq!(
                    unsafe { sql_put_data(h.stmt, (&raw mut header).cast(), length) },
                    SQL_SUCCESS
                );
                elements.fill(99.0);
                drop(elements);
                header.data = std::ptr::null_mut();
                assert!(header.data.is_null());
                let mut state = stmt.inner.lock().unwrap();
                let dae = state.dae.as_mut().unwrap();
                let param = dae.current_param().unwrap();
                let (binding, client_encoding) = (param.binding, param.client_encoding);
                let (value, _) = crate::conversion::param_convert::buffered_dae_to_value(
                    &binding,
                    &mut dae.progress.buffer,
                    false,
                    client_encoding,
                )
                .unwrap();
                let mssql_tds::datatypes::sqltypes::SqlType::Vector(Some(value), dimensions, base) =
                    value
                else {
                    panic!("expected native vector");
                };
                assert_eq!(dimensions, 3);
                assert_eq!(base, crate::conversion::vector::base_type(subtype).unwrap());
                assert_eq!(value.as_f32(), Some(&[1.0, -2.0, 3.5][..]));
            }
        }
    }

    #[test]
    fn vector_dae_rejects_null_concatenation_and_excess_declared_length() {
        use crate::api::odbc_types::{SQL_C_SS_VECTOR, SQL_SS_VECTOR, SqlSsVectorLayout};
        for (mark_null, expected_len, expected_diag) in [
            (true, None, ERR_ATTEMPT_TO_CONCATENATE_NULL),
            (false, Some(1), ERR_DAE_LENGTH_MISMATCH),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), expected_len)
                .with_binding_types(SQL_C_SS_VECTOR, SQL_SS_VECTOR);
            param.set_buffered(true);
            let mut dae = DaeState::for_test(vec![param], Some(0));
            dae.progress.is_null = mark_null;
            dae.progress.put_data_called = mark_null;
            stmt.inner.lock().unwrap().dae = Some(dae);
            let mut elements = [1.0f32];
            let mut header = SqlSsVectorLayout {
                dimensions: 1,
                base_type: 0,
                data: elements.as_mut_ptr(),
            };
            assert_eq!(
                unsafe {
                    sql_put_data(
                        h.stmt,
                        (&raw mut header).cast(),
                        crate::conversion::vector::buffer_size(1) as SqlLen,
                    )
                },
                SQL_ERROR
            );
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records[0].sql_state, expected_diag.state);
            assert!(state.dae.is_none());
        }
    }

    /// A second contribution to a vector is HY019, as in msodbcsql
    /// (`sqlccmd.cpp:4731-4738`, `:11220-11225`). Under
    /// `SQL_LEN_DATA_AT_EXEC(n)` the running total is checked first, so it is
    /// 22026 instead (`:4539-4553`). Either error ends the sequence, as a
    /// Driver Manager does, so the statement and connection stay usable.
    #[test]
    fn a_second_vector_put_fails_and_ends_the_sequence() {
        use crate::api::odbc_types::{
            SQL_C_BINARY, SQL_C_SS_VECTOR, SQL_SS_VECTOR, SqlSsVectorLayout,
        };
        let length = crate::conversion::vector::buffer_size(3);
        for (c_type, declared, target) in [
            (SQL_C_SS_VECTOR, None, DaeTarget::Parameter),
            (SQL_C_BINARY, None, DaeTarget::Parameter),
            (SQL_C_SS_VECTOR, Some(length), DaeTarget::Parameter),
            (SQL_C_BINARY, Some(length), DaeTarget::Parameter),
            (
                SQL_C_SS_VECTOR,
                Some(length),
                DaeTarget::TvpCell {
                    tvp_index: 0,
                    row_index: 0,
                    column_index: 0,
                },
            ),
            (
                SQL_C_BINARY,
                Some(length),
                DaeTarget::TvpCell {
                    tvp_index: 0,
                    row_index: 0,
                    column_index: 0,
                },
            ),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), declared)
                .with_binding_types(c_type, SQL_SS_VECTOR)
                .with_target(target);
            param.set_buffered(true);
            stmt.inner.lock().unwrap().dae = Some(DaeState::for_test(vec![param], Some(0)));
            let length = length as SqlLen;
            let mut first = [1.0f32, 2.0, 3.0];
            let mut second = [7.0f32, 8.0, 9.0];
            let put = |elements: &mut [f32; 3]| {
                let mut header = SqlSsVectorLayout {
                    dimensions: 3,
                    base_type: 0,
                    data: elements.as_mut_ptr(),
                };
                unsafe { sql_put_data(h.stmt, (&raw mut header).cast(), length) }
            };
            assert_eq!(put(&mut first), SQL_SUCCESS);
            assert_eq!(put(&mut second), SQL_ERROR, "C type {c_type}");
            let state = stmt.inner.lock().unwrap();
            let expected = if declared.is_some() {
                ERR_DAE_LENGTH_MISMATCH.state
            } else {
                ERR_NON_CHARACTER_DATA_IN_PIECES.state
            };
            assert_eq!(state.diag_records[0].sql_state, expected, "{declared:?}");
            assert!(state.dae.is_none(), "{declared:?}");
        }
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        let ret = unsafe { sql_put_data(SQL_NULL_HANDLE, std::ptr::null_mut(), 0) };
        assert_eq!(ret, SQL_INVALID_HANDLE);
    }

    #[test]
    fn without_need_data_state_returns_hy010() {
        let h = TestHandles::with_env_dbc_stmt();
        let ret = unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), SQL_NULL_DATA) };
        assert_eq!(ret, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, ERR_FUNCTION_SEQUENCE.state);
    }

    #[test]
    fn before_first_param_data_returns_hy010() {
        // The sequence is active but no parameter is open yet — SQLPutData must
        // reject this as a sequencing error.
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(DaeState::for_test(Vec::new(), None));
        }
        let ret = unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), SQL_NULL_DATA) };
        assert_eq!(ret, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, ERR_FUNCTION_SEQUENCE.state);
    }

    #[test]
    fn tvp_row_control_sentinel_is_captured_without_dereferencing_it() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let control = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 0,
            },
        );
        let end = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 1,
            },
        );
        let mut control = control;
        control.binding.column_size = 1;
        control.set_buffered(true);
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(DaeState::for_test(vec![control, end], Some(0)));
        }

        let ret = unsafe { sql_put_data(h.stmt, 1usize as SqlPointer, 1) };
        assert_eq!(ret, SQL_SUCCESS);

        let state = stmt.inner.lock().unwrap();
        let progress = &state.dae.as_ref().unwrap().progress;
        assert!(progress.put_data_called);
        assert_eq!(progress.tvp_row_batch_count, Some(1));
        assert!(progress.buffer.is_empty());
    }

    #[test]
    fn tvp_row_control_batch_cannot_exceed_reusable_capacity() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut control = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 0,
            },
        );
        control.binding.column_size = 1;
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(DaeState::for_test(vec![control], Some(0)));
        }

        assert_eq!(
            unsafe { sql_put_data(h.stmt, 1usize as SqlPointer, 2) },
            SQL_ERROR
        );
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_INVALID_STRING_OR_BUFFER_LENGTH.state
        );
    }

    #[test]
    fn null_zero_tvp_row_control_marker_stops_the_table() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let control = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 0,
            },
        );
        let end = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 1,
            },
        );
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(DaeState::for_test(vec![control, end], Some(0)));
        }

        let ret = unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), 0) };
        assert_eq!(ret, SQL_SUCCESS);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.dae.as_ref().unwrap().progress.tvp_row_batch_count,
            Some(0)
        );
    }

    #[test]
    fn default_parameter_marker_declares_an_empty_tvp_on_the_first_row_control() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let control = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 0,
            },
        );
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(DaeState::for_test(vec![control], Some(0)));
        }

        let ret = unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), SQL_DEFAULT_PARAM) };
        assert_eq!(ret, SQL_SUCCESS);

        let state = stmt.inner.lock().unwrap();
        let progress = &state.dae.as_ref().unwrap().progress;
        assert!(progress.put_data_called);
        assert_eq!(progress.tvp_row_batch_count, Some(0));
        assert!(progress.buffer.is_empty());
    }

    #[test]
    fn default_parameter_marker_is_rejected_after_the_first_row_control() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let later_control = DaeParam::unbounded(0, std::ptr::null_mut(), None).with_target(
            DaeTarget::TvpRowControl {
                tvp_index: 0,
                row_index: 1,
            },
        );
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(DaeState::for_test(vec![later_control], Some(0)));
        }

        let ret = unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), SQL_DEFAULT_PARAM) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_INVALID_STRING_OR_BUFFER_LENGTH.state
        );
        let progress = &state.dae.as_ref().unwrap().progress;
        assert!(!progress.put_data_called);
        assert_eq!(progress.tvp_row_batch_count, None);
    }

    /// The hazard the missing-binding guard exists to prevent: a defaulted C
    /// type of 0 is not "unknown", it takes the narrow branch. On a UTF-16
    /// buffer the scan stops at the first zero byte, so `"AB"` measures 1 byte
    /// instead of 4 and the rest of the string is dropped with no diagnostic.
    /// `SQLPutData` must refuse the call rather than default the C type.
    #[test]
    fn nts_byte_count_narrows_a_wide_buffer_when_the_c_type_defaults() {
        let wide: [u16; 3] = [0x0041, 0x0042, 0x0000];
        let ptr = wide.as_ptr() as *mut std::ffi::c_void;
        assert_eq!(unsafe { nts_byte_count(ptr, SQL_C_WCHAR) }, 4);
        assert_eq!(unsafe { nts_byte_count(ptr, 0) }, 1);
    }

    #[test]
    fn nts_byte_count_reads_a_misaligned_wide_buffer() {
        let mut storage = [0u16; 4];
        let ptr = unsafe { storage.as_mut_ptr().cast::<u8>().add(1) };
        assert_ne!(
            ptr as usize % std::mem::align_of::<u16>(),
            0,
            "test pointer must be misaligned"
        );
        unsafe {
            ptr.cast::<u16>().write_unaligned(0x0041);
            ptr.add(2).cast::<u16>().write_unaligned(0x0000);
        }

        assert_eq!(unsafe { nts_byte_count(ptr.cast(), SQL_C_WCHAR) }, 2);
    }

    /// `SQLFreeStmt(SQL_RESET_PARAMS)` can clear `bound_params` while a
    /// data-at-execution sequence is still open. Sizing an `SQL_NTS` chunk no
    /// longer needs that live binding: `dae_current_c_type()` reads
    /// `DaeParam::c_type`, snapshotted at execute time, so the call reaches
    /// the same "no client parked" state
    /// `failed_client_checkout_leaves_progress_untouched` covers, rather than
    /// being rejected earlier for a binding that no longer exists. The
    /// truncation a lost snapshot would risk is pinned by
    /// `nts_byte_count_narrows_a_wide_buffer_when_the_c_type_defaults`.
    #[test]
    fn nts_uses_the_snapshotted_c_type_with_bound_params_cleared() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            // `open_dae`'s DaeParam snapshots SQL_C_CHAR; bound_params stays
            // empty, as SQL_RESET_PARAMS would leave it.
            state.dae = Some(open_dae(None));
            assert!(state.bound_params.is_empty());
            assert_eq!(state.dae_current_c_type(), Some(SQL_C_CHAR));
        }
        let narrow = b"AB\0";
        let ret = unsafe {
            sql_put_data(
                h.stmt,
                narrow.as_ptr() as *mut std::ffi::c_void,
                SQL_NTS as SqlLen,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, ERR_FUNCTION_SEQUENCE.state);
        assert_eq!(
            state.dae.as_ref().unwrap().progress.bytes_sent,
            0,
            "a rejected call must not advance the parameter's byte total"
        );
    }

    #[test]
    fn invalid_negative_strlen_returns_hy090() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(open_dae(None));
        }
        let ret = unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), -5) };
        assert_eq!(ret, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_INVALID_STRING_OR_BUFFER_LENGTH.state
        );
    }

    #[test]
    fn null_pointer_with_positive_length_returns_hy009() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(open_dae(None));
        }
        let ret = unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), 5) };
        assert_eq!(ret, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_INVALID_NULL_POINTER.state
        );
        // Rejecting must not charge the parameter for bytes never sent.
        let dae = state.dae.as_ref().expect("sequence still active");
        assert_eq!(dae.progress.bytes_sent, 0);
        assert!(!dae.progress.put_data_called);
    }

    #[test]
    fn zero_length_non_null_chunk_marks_current_param_supplied() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(open_dae(None));
        }

        let mut byte = 0u8;
        let ret = unsafe { sql_put_data(h.stmt, (&mut byte as *mut u8).cast(), 0) };
        assert_eq!(ret, SQL_SUCCESS);

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().expect("sequence still active");
        assert!(dae.progress.put_data_called);
        assert!(!dae.progress.is_null);
        assert_eq!(dae.progress.bytes_sent, 0);
    }

    #[test]
    fn deferred_null_write_rejects_an_in_flight_sequence() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut dae = open_dae(None);
            dae.deferred = true;
            dae.set_call_in_flight(true);
            state.dae = Some(dae);
        }

        let ret = unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), SQL_NULL_DATA) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, ERR_FUNCTION_SEQUENCE.state);
        let dae = state.dae.as_ref().expect("sequence still active");
        assert!(!dae.progress.put_data_called);
        assert!(!dae.progress.is_null);
    }

    #[test]
    fn nts_chunk_length_is_counted_before_terminator() {
        // Counting the terminator would make "abc\0" four bytes. The length
        // guard is what makes that observable without a live client: declared
        // at 3, a correct count fits and a terminator-inclusive one overruns.
        // A mismatch aborts the sequence, so `dae` being gone is the tell.
        for (declared, expect_overrun) in [(3usize, false), (2usize, true)] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let mut state = stmt.inner.lock().unwrap();
                state.dae = Some(open_dae(Some(declared)));
            }

            let mut bytes = b"abc\0".to_vec();
            let ret = unsafe { sql_put_data(h.stmt, bytes.as_mut_ptr().cast(), SQL_NTS as SqlLen) };
            assert_eq!(ret, SQL_ERROR, "declared {declared}: no client to write to");

            let state = stmt.inner.lock().unwrap();
            assert_eq!(
                state.dae.is_none(),
                expect_overrun,
                "declared {declared}: three data bytes must fit in 3 but not in 2"
            );
        }
    }

    /// ODBC states `SQLPutData` lengths in bytes for every C type, so a
    /// two-unit `SQL_C_WCHAR` string is four bytes, not two. Observed the same
    /// way as the narrow case above: declared at 4 it fits, declared at 3 it
    /// overruns and the sequence is torn down.
    #[test]
    fn wide_nts_chunk_length_is_counted_in_bytes() {
        for (declared, expect_overrun) in [(4usize, false), (3usize, true)] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let mut state = stmt.inner.lock().unwrap();
                state.dae = Some(DaeState::for_test(
                    vec![
                        DaeParam::unbounded(0, std::ptr::null_mut(), Some(declared))
                            .with_binding_types(
                                crate::api::odbc_types::SQL_C_WCHAR,
                                crate::api::odbc_types::SQL_WVARCHAR,
                            ),
                    ],
                    Some(0),
                ));
            }

            let mut units: Vec<u16> = "hi".encode_utf16().chain(std::iter::once(0)).collect();
            let ret = unsafe { sql_put_data(h.stmt, units.as_mut_ptr().cast(), SQL_NTS as SqlLen) };
            assert_eq!(ret, SQL_ERROR, "declared {declared}: no client to write to");

            let state = stmt.inner.lock().unwrap();
            assert_eq!(
                state.dae.is_none(),
                expect_overrun,
                "declared {declared}: two wide units must count as four bytes"
            );
        }
    }

    #[test]
    fn failed_client_checkout_leaves_progress_untouched() {
        // A call that cannot write must not move the parameter's counters, or a
        // retry would resume from a byte total the server never received.
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(open_dae(None));
        }

        let mut bytes = b"abc".to_vec();
        let ret = unsafe { sql_put_data(h.stmt, bytes.as_mut_ptr().cast(), 3) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().expect("sequence still active");
        assert_eq!(dae.progress.bytes_sent, 0);
        assert!(!dae.progress.put_data_called);
    }

    #[test]
    fn plp_targets_do_not_retain_the_supplied_chunk() {
        for (c_type, sql_type) in [
            (
                crate::api::odbc_types::SQL_C_WCHAR,
                crate::api::odbc_types::SQL_SS_XML,
            ),
            (
                crate::api::odbc_types::SQL_C_BINARY,
                crate::api::odbc_types::SQL_SS_UDT,
            ),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), None)
                    .with_binding_types(c_type, sql_type);
                param.set_buffered(false);
                let mut state = stmt.inner.lock().unwrap();
                state.dae = Some(DaeState::for_test(vec![param], Some(0)));
            }

            let mut chunk = vec![0x5Au8; 1024 * 1024];
            let ret =
                unsafe { sql_put_data(h.stmt, chunk.as_mut_ptr().cast(), chunk.len() as SqlLen) };
            assert_eq!(ret, SQL_ERROR, "the test has no parked client");

            let state = stmt.inner.lock().unwrap();
            let dae = state.dae.as_ref().expect("sequence still active");
            assert_eq!(dae.progress.buffer.capacity(), 0, "{sql_type}");
            assert_eq!(dae.progress.carry.capacity(), 0, "{sql_type}");
            assert_eq!(dae.progress.unit_carry.capacity(), 0, "{sql_type}");
        }
    }

    /// A parameter whose C type and SQL type disagree on wideness still needs
    /// the checked-out client as this sequence's only mutual-exclusion signal
    /// against a concurrent `SQLParamData` -- the transcoded write still needs
    /// the client, because its output goes to the wire like any other chunk.
    /// No client to check out is therefore the same "something else is using
    /// this sequence" state `failed_client_checkout_leaves_progress_untouched`
    /// covers for the untranscoded path, and a rejected call must leave the
    /// parameter's counters and carry where they were.
    /// `SQL_LEN_DATA_AT_EXEC(n)` promises `n` *application* bytes, while
    /// `ColumnSize` bounds what survives trimming. Conflating the two makes a
    /// value that satisfies both fail at close: `"ab  "` is four bytes the
    /// application really did supply, and two after the overflowing blanks are
    /// trimmed to `varchar(2)`, so a single counter would report `2 != 4` and
    /// reject a correct sequence. The totals are tracked separately.
    #[test]
    fn trimmed_padding_does_not_break_the_declared_length_promise() {
        let limit = crate::conversion::param_convert::dae_length_limit(
            crate::api::odbc_types::SQL_C_CHAR,
            SQL_VARCHAR,
            2,
        )
        .expect("varchar(2) is a bounded declaration")
        .expect("and therefore has a limit");

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(DaeState::for_test(
                vec![
                    DaeParam::unbounded(0, std::ptr::null_mut(), Some(4))
                        .with_binding_types(crate::api::odbc_types::SQL_C_CHAR, SQL_VARCHAR)
                        .with_length_limit(limit),
                ],
                Some(0),
            ));
        }
        // Buffered rather than streamed, so the chunk lands in the accumulator
        // without needing a parked client.
        {
            let mut state = stmt.inner.lock().unwrap();
            let dae = state.dae.as_mut().unwrap();
            dae.deferred = true;
        }

        let mut chunk = *b"ab  ";
        let ret = unsafe { sql_put_data(h.stmt, chunk.as_mut_ptr().cast(), 4) };
        assert_eq!(ret, SQL_SUCCESS, "four supplied bytes satisfy the promise");

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().expect("sequence still active");
        assert_eq!(
            dae.progress.bytes_sent, 4,
            "the declared-length promise counts what the application supplied"
        );
        assert_eq!(
            dae.progress.retained_units, 2,
            "the ColumnSize budget counts only what survived trimming"
        );
        assert_eq!(dae.progress.buffer, b"ab", "the blanks were trimmed away");
    }

    #[test]
    fn buffered_narrow_length_uses_collation_bytes_not_utf8_source_bytes() {
        let limit = crate::conversion::param_convert::dae_length_limit(SQL_C_CHAR, SQL_VARCHAR, 1)
            .unwrap()
            .unwrap();
        let collation = mssql_tds::token::tokens::SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 0,
        };
        let transcode =
            crate::conversion::param_convert::DaeTranscode::new(SQL_C_CHAR, SQL_VARCHAR, collation);
        let mut carry = Vec::new();
        assert_eq!(transcode.push(&mut carry, &[0xC3, 0xA9]).bytes, [0xE9]);

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), None)
                .with_binding_types(SQL_C_CHAR, SQL_VARCHAR)
                .with_length_limit(limit);
            param.transcode = Some(transcode);
            let mut dae = DaeState::for_test(vec![param], Some(0));
            dae.deferred = true;
            state.dae = Some(dae);
            let stored = state
                .dae
                .as_ref()
                .unwrap()
                .current_param()
                .unwrap()
                .transcode
                .unwrap();
            let mut carry = Vec::new();
            assert_eq!(stored.push(&mut carry, &[0xC3, 0xA9]).bytes, [0xE9]);
        }

        let mut value = [0xC3u8, 0xA9];
        assert_eq!(
            unsafe { sql_put_data(h.stmt, value.as_mut_ptr().cast(), 2) },
            SQL_SUCCESS
        );

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().unwrap();
        assert_eq!(dae.progress.bytes_sent, 2);
        assert_eq!(dae.progress.retained_units, 1);
        assert_eq!(dae.progress.buffer, "é".as_bytes());
    }

    #[test]
    fn buffered_narrow_trimming_preserves_partial_utf16_carry() {
        let limit = crate::conversion::param_convert::dae_length_limit(
            crate::api::odbc_types::SQL_C_WCHAR,
            SQL_VARCHAR,
            1,
        )
        .unwrap()
        .unwrap();
        let collation = mssql_tds::token::tokens::SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 0,
        };

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), None)
                .with_binding_types(crate::api::odbc_types::SQL_C_WCHAR, SQL_VARCHAR)
                .with_length_limit(limit);
            param.transcode = Some(crate::conversion::param_convert::DaeTranscode::new(
                crate::api::odbc_types::SQL_C_WCHAR,
                SQL_VARCHAR,
                collation,
            ));
            let mut dae = DaeState::for_test(vec![param], Some(0));
            dae.deferred = true;
            state.dae = Some(dae);
        }

        let mut value = [b'a', 0, b' ', 0, b'x'];
        assert_eq!(
            unsafe { sql_put_data(h.stmt, value.as_mut_ptr().cast(), value.len() as SqlLen) },
            SQL_SUCCESS
        );

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().unwrap();
        assert_eq!(dae.progress.retained_units, 1);
        assert_eq!(dae.progress.buffer, [b'a', 0, b'x']);
        assert_eq!(dae.progress.carry, [b'x']);
    }

    #[test]
    fn streamed_narrow_overflow_reports_22001_after_transcoding() {
        let limit = crate::conversion::param_convert::dae_length_limit(SQL_C_CHAR, SQL_VARCHAR, 1)
            .unwrap()
            .unwrap();
        let collation = mssql_tds::token::tokens::SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0x40,
            sort_id: 0,
        };

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), None)
                .with_binding_types(SQL_C_CHAR, SQL_VARCHAR)
                .with_length_limit(limit);
            param.transcode = Some(crate::conversion::param_convert::DaeTranscode::new(
                SQL_C_CHAR,
                SQL_VARCHAR,
                collation,
            ));
            state.dae = Some(DaeState::for_test(vec![param], Some(0)));
        }

        let mut value = [0xC3u8, 0xA9];
        assert_eq!(
            unsafe { sql_put_data(h.stmt, value.as_mut_ptr().cast(), 2) },
            SQL_ERROR
        );
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_PARAM_STRING_TRUNCATION.state
        );
    }

    #[test]
    fn transcoded_param_without_a_client_returns_hy010() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut param = DaeParam::unbounded(0, std::ptr::null_mut(), None)
                .with_binding_types(crate::api::odbc_types::SQL_C_WCHAR, SQL_VARCHAR);
            param.transcode = Some(crate::conversion::param_convert::DaeTranscode::new(
                crate::api::odbc_types::SQL_C_WCHAR,
                SQL_VARCHAR,
                mssql_tds::token::tokens::SqlCollation::default(),
            ));
            state.dae = Some(DaeState::for_test(vec![param], Some(0)));
        }

        let mut bytes: Vec<u8> = "ab".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let len = bytes.len() as SqlLen;
        let ret = unsafe { sql_put_data(h.stmt, bytes.as_mut_ptr().cast(), len) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().expect("sequence still active");
        assert_eq!(dae.progress.bytes_sent, 0);
        assert!(!dae.progress.put_data_called);
        assert!(dae.progress.carry.is_empty());
    }

    /// The realignment carry needs the same rollback the transcoder carry gets.
    /// `fit_chunk` folds this call's split unit into `unit_carry` before the
    /// checkout runs, and a failed checkout is retriable -- it neither advances
    /// the counters nor tears the sequence down -- so an application may hand
    /// the same chunk over again. Against an advanced `unit_carry` the retry
    /// re-joins bytes this call already took: `[61 00 62]` would store `[62]`,
    /// and the retry would build `[62 61 00 62]`, prepending a stray byte with
    /// no diagnostic. Restoring the entry state keeps the retry faithful.
    #[test]
    fn failed_checkout_restores_the_partial_unit_carry() {
        let limit = crate::conversion::param_convert::dae_length_limit(
            crate::api::odbc_types::SQL_C_WCHAR,
            crate::api::odbc_types::SQL_WVARCHAR,
            10,
        )
        .expect("nvarchar(10) is a bounded declaration")
        .expect("and therefore has a limit");

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            // Wide in, wide out: no transcoder, so the bytes pass through and
            // only the split-unit realignment holds anything back.
            let param = DaeParam::unbounded(0, std::ptr::null_mut(), None)
                .with_binding_types(
                    crate::api::odbc_types::SQL_C_WCHAR,
                    crate::api::odbc_types::SQL_WVARCHAR,
                )
                .with_length_limit(limit);
            state.dae = Some(DaeState::for_test(vec![param], Some(0)));
        }

        // Ends part-way through a code unit, so `fit_chunk` holds `0x62` back.
        let mut chunk = [0x61u8, 0x00, 0x62];
        let ret = unsafe { sql_put_data(h.stmt, chunk.as_mut_ptr().cast(), 3) };
        assert_eq!(ret, SQL_ERROR, "the fixture parks no client to check out");

        let state = stmt.inner.lock().unwrap();
        let dae = state.dae.as_ref().expect("sequence still active");
        assert!(
            dae.progress.unit_carry.is_empty(),
            "a failed checkout must leave the realignment carry as it found it"
        );
        assert_eq!(dae.progress.bytes_sent, 0);
        assert_eq!(dae.progress.retained_units, 0);
        assert!(!dae.progress.put_data_called);
    }

    /// `SQL_DATA_AT_EXEC` declares no total, so nothing bounds how large
    /// The accumulator behind a data-at-execution parameter can grow to
    /// whatever `SQLPutData` claims. A reservation this call can never satisfy
    /// must fail cleanly with `HY001` instead of letting `Vec`'s default
    /// infallible allocation abort the process this driver is loaded into.
    /// Checked before any client is checked out, so this doesn't need one
    /// parked: a byte count near `usize::MAX` fails `try_reserve` on any real
    /// system without actually exhausting its memory, and `data_ptr` is never
    /// read at that length -- the call returns before the unsafe slice is
    /// constructed.
    #[test]
    fn oversized_transcoded_chunk_returns_hy001_without_aborting() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(DaeState::for_test(
                vec![
                    DaeParam::unbounded(0, std::ptr::null_mut(), None)
                        .with_binding_types(crate::api::odbc_types::SQL_C_WCHAR, SQL_VARCHAR),
                ],
                Some(0),
            ));
        }

        let mut token = 0u8;
        let ret =
            unsafe { sql_put_data(h.stmt, (&mut token as *mut u8).cast(), isize::MAX as SqlLen) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, ERR_MEMORY_ALLOCATION.state);
        assert!(
            !state.needs_data(),
            "an unsatisfiable reservation must abandon the sequence, not leave it retriable"
        );
    }

    #[test]
    fn over_declared_dae_length_returns_22026() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.dae = Some(open_dae(Some(2)));
        }

        let mut bytes = *b"abc";
        let ret = unsafe { sql_put_data(h.stmt, bytes.as_mut_ptr().cast(), 3) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_DAE_LENGTH_MISMATCH.state
        );
        assert!(!state.needs_data());
    }

    #[test]
    fn null_after_value_chunks_returns_hy020() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut dae = open_dae(None);
            dae.progress.put_data_called = true;
            dae.progress.bytes_sent = 3;
            state.dae = Some(dae);
        }

        let ret = unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), SQL_NULL_DATA) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_ATTEMPT_TO_CONCATENATE_NULL.state
        );
        assert!(!state.needs_data());
    }

    /// A zero-length chunk with a non-null pointer is a present empty value, so
    /// the parameter is already committed to being non-NULL even though no
    /// bytes were sent.
    #[test]
    fn null_after_empty_value_chunk_returns_hy020() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut dae = open_dae(None);
            dae.progress.put_data_called = true;
            state.dae = Some(dae);
        }

        let ret = unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), SQL_NULL_DATA) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_ATTEMPT_TO_CONCATENATE_NULL.state
        );
        assert!(!state.needs_data());
    }

    #[test]
    fn value_chunk_after_null_returns_hy020() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            let mut dae = open_dae(None);
            dae.progress.is_null = true;
            state.dae = Some(dae);
        }

        let mut bytes = *b"abc";
        let ret = unsafe { sql_put_data(h.stmt, bytes.as_mut_ptr().cast(), 3) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_ATTEMPT_TO_CONCATENATE_NULL.state
        );
        assert!(!state.needs_data());
    }
}
